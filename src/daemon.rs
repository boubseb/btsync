//! J2 · démon btsyncd : boucle de réconciliation.
//!
//! Chaque seconde, il compare l'état voulu (sorties Bluetooth connectées et actives, délais
//! calculés par le moteur) à l'état réel du graphe PipeWire, et corrige l'écart :
//!   - un processus `pipewire -c` par sortie (nœud de délai) : brancher ou retirer un casque ne
//!     touche pas aux autres ; un processus pour le sink commun `btsync`, présent seulement
//!     s'il y a au moins une sortie (sinon WirePlumber renvoie le son vers le sink par défaut) ;
//!   - délais réappliqués si l'écart dépasse l'hystérésis, avec fondu pour les grands sauts ;
//!   - `ProcessLatency` = délai inséré, pour que `btsync` annonce max(L) aux lecteurs vidéo ;
//!   - processus mort ou nœud disparu (PipeWire redémarré, veille) : recréé au tour suivant.
//!
//! Pilotage (pour la CLI aujourd'hui, l'extension GNOME demain) :
//!   - ~/.config/btsync/config.json : sorties désactivées, offsets par modèle + codec (relu à chaque tour)
//!   - $XDG_RUNTIME_DIR/btsync/status.json : état publié à chaque tour

use crate::{Headset, engine, j1};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TICK: Duration = Duration::from_secs(1);
/// Délai accordé à un processus pour faire apparaître son nœud.
const NODE_GRACE: Duration = Duration::from_secs(5);
/// Au-delà de 3 démarrages en 30 s, on attend avant de relancer une sortie.
const RESPAWN_WINDOW: Duration = Duration::from_secs(30);
const RESPAWN_MAX: usize = 3;
/// Une commande de délai non suivie d'effet (nœud jamais lancé) est retentée à ce rythme.
const APPLY_RETRY: Duration = Duration::from_secs(5);
/// Montée du volume d'une nouvelle sortie.
const FADE_IN: Duration = Duration::from_millis(200);
/// En dessous, une latence Bluetooth annoncée est inconnue : juste après une connexion, tant
/// qu'il n'a jamais joué, le sink annonce 0 ms.
const MIN_BT_LATENCY_MS: f64 = 40.0;

// ── Chemins ─────────────────────────────────────────────────────────────────

fn env_dir(var: &str, fallback: impl FnOnce() -> PathBuf) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(fallback)
}

pub fn runtime_dir() -> PathBuf {
    env_dir("XDG_RUNTIME_DIR", || PathBuf::from(format!("/tmp/btsync-{}", unsafe { libc::getuid() }))).join("btsync")
}

pub fn config_path() -> PathBuf {
    env_dir("XDG_CONFIG_HOME", || env_dir("HOME", || PathBuf::from("/tmp")).join(".config"))
        .join("btsync")
        .join("config.json")
}

pub fn status_path() -> PathBuf {
    runtime_dir().join("status.json")
}

// ── Configuration utilisateur ───────────────────────────────────────────────

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct Config {
    /// Correction (ms) par clé de profil (modèle + codec) : > 0 si la sortie est plus lente
    /// que ne l'annonce PipeWire.
    #[serde(default)]
    pub offsets: HashMap<String, f64>,
    /// Sorties Bluetooth exclues du groupe (elles y sont par défaut).
    #[serde(default)]
    pub disabled: HashSet<String>,
    /// Sorties filaires ajoutées au groupe (elles n'y sont pas par défaut : le son ne doit pas
    /// partir dans la pièce sans qu'on l'ait demandé).
    #[serde(default)]
    pub enabled: HashSet<String>,
    /// Liaisons maintenues actives en permanence (pas de suspension entre deux lectures).
    #[serde(default)]
    pub keep_alive: bool,
    /// LE Audio : auto (si PC et écouteurs le gèrent), force, off.
    #[serde(default)]
    pub le_mode: crate::le::LeMode,
}

pub fn load_config(path: &Path) -> Config {
    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save_config(path: &Path, c: &Config) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // Écriture atomique : le démon ne lit jamais un fichier à moitié écrit.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(c).unwrap()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

fn headset_key(h: &Headset) -> String {
    let codec = h.pipewire_codec.clone().or_else(|| h.transports.first().map(|t| t.codec.clone()));
    engine::profile_key(h.modalias.as_deref(), &h.name, codec.as_deref())
}

/// Une sortie possible du groupe : casque/enceinte Bluetooth ou sortie filaire de la carte son.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub label: String,
    pub name: String,
    pub key: String,
    pub wired: bool,
    pub enabled: bool,
    pub codec: Option<String>,
    pub sink: Option<String>,
    /// Profil utilisable (A2DP/BAP pour le Bluetooth ; toujours vrai en filaire).
    pub usable: bool,
    pub delay_report_ms: Option<f64>,
    /// LE Audio : Presentation Delay négocié (ms).
    pub le_delay_ms: Option<f64>,
    /// Profil PipeWire actif (a2dp-sink, bap-sink, headset-head-unit…).
    pub profile: Option<String>,
}

/// Port de sortie actif de chaque périphérique ALSA : id du périphérique → (nom, description).
fn alsa_routes(dump: &serde_json::Value) -> HashMap<u64, (String, String)> {
    let mut m = HashMap::new();
    for o in dump.as_array().into_iter().flatten() {
        if !o.get("type").and_then(|t| t.as_str()).is_some_and(|t| t.ends_with(":Device")) {
            continue;
        }
        let Some(id) = o["id"].as_u64() else { continue };
        for r in o.pointer("/info/params/Route").and_then(|r| r.as_array()).into_iter().flatten() {
            if r.get("direction").and_then(|d| d.as_str()) == Some("Output") {
                let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("?").to_string();
                let desc = r.get("description").and_then(|v| v.as_str()).unwrap_or(&name).to_string();
                m.insert(id, (name, desc));
            }
        }
    }
    m
}

/// Étiquette lisible d'un port ALSA.
fn wired_label(route: &str) -> String {
    if route.contains("speaker") {
        "pc-haut-parleurs".into()
    } else if route.contains("headphone") {
        "pc-casque-jack".into()
    } else if route.starts_with("hdmi") {
        format!("pc-{}", route.replace("-output", ""))
    } else {
        format!("pc-{}", j1::label_of(route))
    }
}

/// Toutes les sorties possibles, Bluetooth d'abord, avec leur état d'activation.
pub fn candidates(dump: &serde_json::Value, headsets: &[Headset], cfg: &Config) -> Vec<Candidate> {
    let names: Vec<String> = headsets.iter().map(|h| h.name.clone()).collect();
    let mut out: Vec<Candidate> = headsets
        .iter()
        .zip(unique_labels(&names))
        .map(|(h, label)| {
            let key = headset_key(h);
            Candidate {
                label,
                name: h.name.clone(),
                enabled: !cfg.disabled.contains(&key),
                key,
                wired: false,
                codec: h.pipewire_codec.clone(),
                sink: h.pipewire_sink.clone(),
                usable: usable_profile(h.pipewire_profile.as_deref()),
                profile: h.pipewire_profile.clone(),
                delay_report_ms: h.transports.iter().find_map(|t| t.delay_report_ms).filter(|d| *d > 0.0),
                le_delay_ms: h.transports.iter().find_map(|t| t.le.as_ref()?.presentation_delay_ms).filter(|d| *d > 0.0),
            }
        })
        .collect();
    let routes = alsa_routes(dump);
    let mut wired: Vec<Candidate> = Vec::new();
    for o in dump.as_array().into_iter().flatten() {
        let props = o.pointer("/info/props");
        let s = |k: &str| props.and_then(|p| p.get(k)).and_then(|v| v.as_str());
        if s("media.class") != Some("Audio/Sink") || s("device.api") != Some("alsa") {
            continue;
        }
        let Some(node) = s("node.name") else { continue };
        let dev = props.and_then(|p| p.get("device.id")).and_then(|v| v.as_u64());
        let (route, desc) = dev
            .and_then(|d| routes.get(&d).cloned())
            .unwrap_or_else(|| (node.to_string(), s("node.description").unwrap_or(node).to_string()));
        // Haut-parleurs internes du PC : jamais proposés (choix de l'utilisateur, sans intérêt ici).
        if route.contains("speaker") {
            continue;
        }
        let key = format!("alsa:{node}|{route}");
        // Carte son USB (écouteurs USB-C, DAC, casque USB) : nommée d'après l'appareil, pas
        // d'après le type de port, pour ne pas la confondre avec la prise jack du PC.
        // La clé ne change pas : un réglage déjà enregistré reste valable.
        let usb = s("device.bus") == Some("usb");
        let product = s("api.alsa.card.name").or(s("device.product.name")).or(s("node.description")).unwrap_or(node);
        let (label, name) = if usb {
            (format!("usb-{}", j1::label_of(product)), format!("USB · {product}"))
        } else {
            (wired_label(&route), format!("PC · {desc}"))
        };
        wired.push(Candidate {
            label,
            name,
            enabled: cfg.enabled.contains(&key),
            key,
            wired: true,
            codec: Some("pcm".into()),
            sink: Some(node.to_string()),
            usable: true,
            delay_report_ms: None,
            le_delay_ms: None,
            profile: None,
        });
    }
    wired.sort_by(|a, b| a.label.cmp(&b.label));
    out.extend(wired);
    out
}

/// Sorties actuelles, lues en direct (pour la CLI).
fn current_candidates() -> Result<(Vec<Candidate>, Config), String> {
    let dump = pw_dump().ok_or("pw-dump indisponible")?;
    let conn = zbus::blocking::Connection::system().map_err(|e| format!("bus système : {e}"))?;
    let report = crate::probe_on(&conn, &crate::parse_pw_sinks(&dump)).map_err(|e| format!("BlueZ : {e}"))?;
    let cfg = load_config(&config_path());
    Ok((candidates(&dump, &report.headsets, &cfg), cfg))
}

fn pick(cands: Vec<Candidate>, wanted: &str) -> Result<Candidate, String> {
    if let Some(c) = cands.iter().find(|c| c.label == wanted) {
        return Ok(c.clone());
    }
    let mut hits: Vec<Candidate> = cands.iter().filter(|c| c.label.starts_with(wanted)).cloned().collect();
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => Err(format!(
            "aucune sortie ne correspond à « {wanted} ». Disponibles : {}",
            cands.iter().map(|c| c.label.as_str()).collect::<Vec<_>>().join(", ")
        )),
        _ => Err(format!("« {wanted} » est ambigu : {}", hits.iter().map(|c| c.label.as_str()).collect::<Vec<_>>().join(", "))),
    }
}

pub fn set_offset(wanted: &str, ms: f64) -> Result<String, String> {
    if !(-500.0..=500.0).contains(&ms) {
        return Err("offset hors bornes : −500 à 500 ms".into());
    }
    let (cands, mut c) = current_candidates()?;
    let key = pick(cands, wanted)?.key;
    if ms == 0.0 {
        c.offsets.remove(&key);
    } else {
        c.offsets.insert(key.clone(), ms);
    }
    save_config(&config_path(), &c)?;
    Ok(key)
}

pub fn set_keep_alive(on: bool) -> Result<(), String> {
    let path = config_path();
    let mut c = load_config(&path);
    c.keep_alive = on;
    save_config(&path, &c)
}

pub fn set_enabled(wanted: &str, on: bool) -> Result<String, String> {
    let (cands, mut c) = current_candidates()?;
    let cand = pick(cands, wanted)?;
    let set = if cand.wired { &mut c.enabled } else { &mut c.disabled };
    // filaire : présent dans `enabled` = actif ; Bluetooth : présent dans `disabled` = inactif
    if on == cand.wired {
        set.insert(cand.key.clone());
    } else {
        set.remove(&cand.key);
    }
    save_config(&config_path(), &c)?;
    Ok(cand.label)
}

/// `btsync outputs` : liste des sorties et de leur état.
pub fn print_outputs() {
    let (cands, _) = current_candidates().unwrap_or_else(|e| crate::die(e));
    for c in cands {
        println!(
            "{} {:<20} {}{}",
            if c.enabled && c.usable { "☑" } else { "☐" },
            c.label,
            c.name,
            if c.usable { String::new() } else { "  (profil inutilisable, ex. appel HFP)".into() }
        );
    }
    println!("\nbtsync enable <sortie> | btsync disable <sortie>");
}

// ── État publié ─────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct Counters {
    pub spawns: u64,
    pub child_exits: u64,
    pub node_timeouts: u64,
    pub delay_updates: u64,
    pub fades: u64,
    pub bluez_errors: u64,
    pub pw_errors: u64,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct OutputStatus {
    pub label: String,
    pub name: String,
    pub key: String,
    pub enabled: bool,
    pub codec: Option<String>,
    pub sink: Option<String>,
    pub pw_latency_ms: Option<f64>,
    pub offset_ms: f64,
    /// Delay Report du casque, s'il en envoie un (affiché, pas encore utilisé : PipeWire
    /// peut déjà l'intégrer à sa latence).
    pub delay_report_ms: Option<f64>,
    /// LE Audio : Presentation Delay annoncé (ms).
    #[serde(default)]
    pub le_delay_ms: Option<f64>,
    /// Origine de la latence : filaire, le-audio, delay-report, calibrée ou estimée.
    #[serde(default)]
    pub latency_source: String,
    pub total_latency_ms: Option<f64>,
    pub delay_ms: Option<f64>,
    pub applied_delay_ms: Option<f64>,
    pub node_state: Option<String>,
    pub pid: Option<u32>,
    /// Bluetooth : codecs A2DP proposés par l'appareil (un profil PipeWire chacun).
    #[serde(default)]
    pub codecs: Vec<CodecChoice>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct CodecChoice {
    /// Profil PipeWire (ex. « a2dp-sink-sbc_xq »).
    pub profile: String,
    /// Nom lisible du codec (ex. « SBC-XQ »).
    pub codec: String,
    pub active: bool,
}

/// Carte PipeWire d'une sortie Bluetooth, d'après son sink « bluez_output.AA:BB:… ».
fn bt_card<'a>(dump: &'a serde_json::Value, sink: &str) -> Option<&'a serde_json::Value> {
    let addr = sink.strip_prefix("bluez_output.")?.split('.').next()?;
    let card_name = format!("bluez_card.{}", addr.replace(':', "_"));
    dump.as_array()?.iter().find(|o| o.pointer("/info/props/device.name").and_then(|v| v.as_str()) == Some(card_name.as_str()))
}

/// Codecs A2DP disponibles : profils « a2dp-sink* » dont la description finit par « codec X ».
pub fn bt_codecs(dump: &serde_json::Value, sink: &str) -> Vec<CodecChoice> {
    let Some(card) = bt_card(dump, sink) else { return Vec::new() };
    let active = card.pointer("/info/params/Profile/0/name").and_then(|v| v.as_str()).unwrap_or("");
    card.pointer("/info/params/EnumProfile")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let name = p.get("name")?.as_str()?;
            if !name.starts_with("a2dp-sink") || p.get("available").and_then(|a| a.as_str()) == Some("no") {
                return None;
            }
            let desc = p.get("description").and_then(|v| v.as_str()).unwrap_or(name);
            let codec = desc.rsplit_once("codec ").map(|(_, c)| c.trim_end_matches(')').trim().to_string()).unwrap_or_else(|| name.to_string());
            Some(CodecChoice { profile: name.to_string(), codec, active: name == active })
        })
        .collect()
}

/// `btsync codec SORTIE CODEC` : bascule l'appareil Bluetooth sur ce codec (profil A2DP).
/// WirePlumber retient le profil choisi pour les prochaines connexions.
pub fn set_codec(wanted: &str, codec: &str) -> Result<String, String> {
    let dump = pw_dump().ok_or("pw-dump indisponible")?;
    let (cands, _) = current_candidates()?;
    let cand = pick(cands, wanted)?;
    let sink = cand.sink.clone().filter(|s| s.starts_with("bluez_output.")).ok_or(format!("{} : pas une sortie Bluetooth connectée", cand.label))?;
    let choices = bt_codecs(&dump, &sink);
    let want = codec.to_lowercase();
    let choice = choices
        .iter()
        .find(|c| c.profile == codec || c.codec.to_lowercase() == want)
        .ok_or(format!("codec « {codec} » indisponible ; possibles : {}", choices.iter().map(|c| c.codec.as_str()).collect::<Vec<_>>().join(", ")))?;
    let card = bt_card(&dump, &sink).ok_or("carte Bluetooth introuvable")?;
    let id = card["id"].as_u64().ok_or("carte Bluetooth sans id")?;
    let index = card
        .pointer("/info/params/EnumProfile")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(choice.profile.as_str()))
        .and_then(|p| p.get("index")?.as_u64())
        .ok_or("profil introuvable")?;
    let ok = Command::new("wpctl").args(["set-profile", &id.to_string(), &index.to_string()]).status().is_ok_and(|s| s.success());
    if !ok {
        return Err(format!("{} : bascule vers {} impossible (wpctl)", cand.label, choice.codec));
    }
    Ok(format!("{} : codec {}", cand.label, choice.codec))
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct Status {
    pub pid: u32,
    pub started_unix: u64,
    pub updated_unix: u64,
    pub uptime_s: u64,
    pub combine_pid: Option<u32>,
    /// Latence que le sink `btsync` annonce aux applications (synchro image).
    pub announced_latency_ms: Option<f64>,
    #[serde(default)]
    pub keep_alive: bool,
    /// Mode LE Audio choisi (auto, force, off).
    #[serde(default)]
    pub le_mode: String,
    /// Le PC peut faire du LE Audio (contrôleur ≥ 5.2 et BlueZ prêt), sinon pourquoi.
    #[serde(default)]
    pub pc_le_audio: bool,
    #[serde(default)]
    pub pc_le_blockers: Vec<String>,
    pub outputs: Vec<OutputStatus>,
    pub events: Counters,
    pub last_error: Option<String>,
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ── Processus PipeWire ──────────────────────────────────────────────────────

struct Proc {
    child: Child,
    target: String,
    keep_alive: bool,
    started: Instant,
    node_seen: bool,
}

fn spawn_pipewire(conf: &Path) -> std::io::Result<Child> {
    let mut c = Command::new("pipewire");
    c.arg("-c").arg(conf).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // Si le démon meurt, ses processus PipeWire meurent avec lui : repli sûr garanti.
    unsafe {
        c.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    c.spawn()
}

fn stop(p: &mut Proc) {
    let _ = p.child.kill();
    let _ = p.child.wait();
}

fn pw_dump() -> Option<serde_json::Value> {
    let out = Command::new("pw-dump").stderr(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn pw_cli_set(id: u64, param: &str, pod: &str) -> bool {
    Command::new("pw-cli")
        .args(["set-param", &id.to_string(), param, pod])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn set_volume(id: u64, v: f64) -> bool {
    pw_cli_set(id, "Props", &format!("{{ volume = {v} }}"))
}

fn ramp(id: u64, from: f64, to: f64, total: Duration) {
    let steps = 5;
    for i in 1..=steps {
        set_volume(id, from + (to - from) * i as f64 / steps as f64);
        std::thread::sleep(total / steps);
    }
}

/// Nœuds PipeWire par nom : (id, état, objet complet).
fn nodes_by_name(dump: &serde_json::Value) -> HashMap<String, (u64, Option<String>, &serde_json::Value)> {
    let mut m = HashMap::new();
    for o in dump.as_array().into_iter().flatten() {
        if !o.get("type").and_then(|t| t.as_str()).is_some_and(|t| t.ends_with(":Node")) {
            continue;
        }
        let (Some(id), Some(name)) = (o["id"].as_u64(), o.pointer("/info/props/node.name").and_then(|v| v.as_str())) else {
            continue;
        };
        let state = o.pointer("/info/state").and_then(|v| v.as_str()).map(String::from);
        m.insert(name.to_string(), (id, state, o));
    }
    m
}

/// clock.quantum et clock.rate depuis la métadonnée « settings ».
/// Note : un écart de latence Bluetooth d'exactement un quantum (21,3 ms à 1024/48 kHz,
/// ex. Buds2 Pro 167,7 ↔ 189 ms) vient de qui pilote le graphe (sortie « driver » ou suiveuse) :
/// c'est un vrai tampon en plus, PipeWire a raison, on suit sa valeur.

/// Une application envoie-t-elle vraiment du son dans btsync (ou dans le sink de calibration) ?
/// « Le nœud tourne » ne suffit pas : une sortie maintenue active fait tourner tout le groupe.
fn app_playing(dump: &serde_json::Value) -> bool {
    let Some(objs) = dump.as_array() else { return false };
    let mut sinks = HashSet::new();
    let mut streams = HashSet::new();
    for o in objs {
        let Some(id) = o.get("id").and_then(|v| v.as_u64()) else { continue };
        let props = o.pointer("/info/props");
        let name = props.and_then(|p| p.get("node.name")).and_then(|v| v.as_str()).unwrap_or("");
        let class = props.and_then(|p| p.get("media.class")).and_then(|v| v.as_str()).unwrap_or("");
        let running = o.pointer("/info/state").and_then(|v| v.as_str()) == Some("running");
        if name == "btsync" || name == "btsync.calib" {
            sinks.insert(id);
        } else if running && class.starts_with("Stream/Output/Audio") {
            streams.insert(id);
        }
    }
    objs.iter().any(|o| {
        o.get("type").and_then(|v| v.as_str()) == Some("PipeWire:Interface:Link")
            && o.pointer("/info/input-node-id").and_then(|v| v.as_u64()).is_some_and(|i| sinks.contains(&i))
            && o.pointer("/info/output-node-id").and_then(|v| v.as_u64()).is_some_and(|i| streams.contains(&i))
    })
}

fn clock(dump: &serde_json::Value) -> (f64, f64) {
    let (mut q, mut r) = (1024.0, 48000.0);
    for o in dump.as_array().into_iter().flatten() {
        if o.pointer("/props/metadata.name").and_then(|v| v.as_str()) != Some("settings") {
            continue;
        }
        for e in o.get("metadata").and_then(|m| m.as_array()).into_iter().flatten() {
            let v = e.get("value").and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()));
            match (e.get("key").and_then(|k| k.as_str()), v) {
                (Some("clock.quantum"), Some(v)) if v > 0.0 => q = v,
                (Some("clock.rate"), Some(v)) if v > 0.0 => r = v,
                _ => {}
            }
        }
    }
    (q, r)
}

fn usable_profile(p: Option<&str>) -> bool {
    p.is_some_and(|p| p.starts_with("a2dp") || p.starts_with("bap"))
}

/// Étiquettes uniques : deux casques du même nom deviennent « x » et « x-2 ».
fn unique_labels(names: &[String]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    names
        .iter()
        .map(|n| {
            let base = j1::label_of(n);
            let c = seen.entry(base.clone()).or_insert(0);
            *c += 1;
            if *c == 1 { base } else { format!("{base}-{c}") }
        })
        .collect()
}

// ── Démon ───────────────────────────────────────────────────────────────────

struct Daemon {
    conn: Option<zbus::blocking::Connection>,
    mon: Option<crate::pwmon::PwMonitor>,
    rundir: PathBuf,
    delays: HashMap<String, Proc>,
    combine: Option<Proc>,
    spawn_log: HashMap<String, VecDeque<Instant>>,
    last_apply: HashMap<String, (Instant, f64)>,
    faded_in: HashSet<String>,
    /// Dernière latence valide par clé de profil (survit aux reconnexions).
    known_latency: HashMap<String, f64>,
    /// Dernier délai calculé par étiquette : valeur initiale d'un nœud recréé.
    last_target: HashMap<String, f64>,
    /// ProcessLatency annoncée par étiquette (ms).
    announced: HashMap<String, f64>,
    /// Nœuds qui ont déjà joué : avant, leur graphe n'existe pas et ne lit pas les commandes.
    ran: HashSet<String>,
    /// Sorties dont la création attend un tour, le temps que le moteur calcule leur délai.
    deferred: HashSet<String>,
    /// Sorties qui ont fait une vraie lecture depuis leur connexion (nœud passif vu en marche).
    played: HashSet<String>,
    /// Sorties autorisées au maintien actif : vraie lecture terminée depuis la connexion.
    /// Envoyer du silence dès la connexion laisse les Galaxy Buds muets (constaté 2 fois sur 2).
    ka_ready: HashSet<String>,
    /// Dernière bascule de profil LE Audio / classique par appareil (anti-boucle).
    le_switch_at: HashMap<String, Instant>,
    status: Status,
    started: Instant,
}

impl Daemon {
    /// Bascule la carte Bluetooth d'un appareil en LE Audio ou en A2DP selon le mode.
    /// Au plus une tentative toutes les 30 s par appareil : si l'appareil refuse, on n'insiste pas.
    fn apply_le_mode(&mut self, dump: &serde_json::Value, addr: &str, name: &str, mode: crate::le::LeMode, pc_le: bool) {
        let card_name = format!("bluez_card.{}", addr.replace(':', "_"));
        let Some(card) = dump.as_array().into_iter().flatten().find(|o| {
            o.pointer("/info/props/device.name").and_then(|v| v.as_str()) == Some(card_name.as_str())
        }) else {
            return;
        };
        let Some(id) = card["id"].as_u64() else { return };
        let profiles: Vec<crate::le::Profile> = card
            .pointer("/info/params/EnumProfile")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some(crate::le::Profile {
                    index: p.get("index")?.as_u64()?,
                    name: p.get("name")?.as_str()?.to_string(),
                    available: p.get("available").and_then(|a| a.as_str()) != Some("no"),
                })
            })
            .collect();
        let active = card
            .pointer("/info/params/Profile/0/name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let Some(index) = crate::le::wanted_profile(mode, pc_le, &profiles, active) else { return };
        if self.le_switch_at.get(addr).is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
            return;
        }
        self.le_switch_at.insert(addr.to_string(), Instant::now());
        let target = profiles.iter().find(|p| p.index == index).map(|p| p.name.as_str()).unwrap_or("?");
        log(format!("{name} : profil {active} → {target} (LE Audio {})", mode.as_str()));
        let ok = std::process::Command::new("wpctl")
            .args(["set-profile", &id.to_string(), &index.to_string()])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            self.error(format!("{name} : bascule vers {target} impossible"));
        }
    }
}

pub fn set_le_mode(mode: crate::le::LeMode) -> Result<(), String> {
    if mode == crate::le::LeMode::Force {
        let conn = zbus::blocking::Connection::system().map_err(|e| format!("bus système : {e}"))?;
        let report = crate::probe_on(&conn, &HashMap::new()).map_err(|e| format!("BlueZ : {e}"))?;
        if !report.adapters.iter().any(|a| a.le_audio_unicast) {
            let why: Vec<String> = report.adapters.iter().flat_map(|a| a.le_audio_blockers.clone()).collect();
            return Err(format!("LE Audio forcé impossible sur ce PC : {}", if why.is_empty() { "aucun contrôleur LE Audio".into() } else { why.join(" ; ") }));
        }
    }
    let path = config_path();
    let mut c = load_config(&path);
    c.le_mode = mode;
    save_config(&path, &c)
}

fn log(msg: impl AsRef<str>) {
    eprintln!("btsyncd: {}", msg.as_ref());
}

impl Daemon {
    fn error(&mut self, msg: String) {
        log(&msg);
        self.status.last_error = Some(msg);
    }

    fn may_spawn(&mut self, label: &str) -> bool {
        let q = self.spawn_log.entry(label.to_string()).or_default();
        while q.front().is_some_and(|t| t.elapsed() > RESPAWN_WINDOW) {
            q.pop_front();
        }
        if q.len() >= RESPAWN_MAX {
            return false;
        }
        q.push_back(Instant::now());
        true
    }

    fn spawn(&mut self, label: &str, conf_text: String, target: String) -> Option<Proc> {
        if !self.may_spawn(label) {
            return None;
        }
        let conf = self.rundir.join(format!("{label}.conf"));
        if let Err(e) = std::fs::write(&conf, conf_text) {
            self.error(format!("{}: {e}", conf.display()));
            return None;
        }
        match spawn_pipewire(&conf) {
            Ok(child) => {
                self.status.events.spawns += 1;
                log(format!("lancé {label} (pid {}) → {target}", child.id()));
                Some(Proc { child, target, keep_alive: false, started: Instant::now(), node_seen: false })
            }
            Err(e) => {
                self.error(format!("pipewire -c {} : {e}", conf.display()));
                None
            }
        }
    }

    fn tick(&mut self) {
        // 1. État réel : miroir du graphe PipeWire (un seul pw-dump --monitor)
        if self.mon.as_ref().is_none_or(|m| m.ended()) {
            if self.mon.take().is_some() {
                self.status.events.pw_errors += 1;
                log("moniteur PipeWire interrompu (PipeWire redémarre ?), reprise");
            }
            match crate::pwmon::PwMonitor::start() {
                Ok(m) => self.mon = Some(m),
                Err(e) => {
                    self.status.events.pw_errors += 1;
                    self.error(format!("pw-dump --monitor : {e}"));
                    return;
                }
            }
        }
        let Some(mon) = self.mon.as_mut() else { return };
        if !mon.healthy() {
            return; // graphe complet pas encore reçu
        }
        let dump = mon.snapshot();
        let playing = app_playing(&dump);
        let conn = match self.conn.take().map(Ok).unwrap_or_else(zbus::blocking::Connection::system) {
            Ok(c) => c,
            Err(e) => {
                self.status.events.bluez_errors += 1;
                self.error(format!("bus système : {e}"));
                return;
            }
        };
        let report = match crate::probe_on(&conn, &crate::parse_pw_sinks(&dump)) {
            Ok(r) => {
                self.conn = Some(conn);
                r
            }
            Err(e) => {
                // connexion jetée : recréée au tour suivant
                self.status.events.bluez_errors += 1;
                self.error(format!("BlueZ : {e}"));
                return;
            }
        };
        let cfg = load_config(&config_path());
        let nodes = nodes_by_name(&dump);
        let (quantum, rate) = clock(&dump);

        // 2. État voulu
        // LE Audio : bascule des écouteurs selon le mode, puis exclusion en mode forcé.
        let pc_le = report.adapters.iter().any(|a| a.le_audio_unicast);
        self.status.pc_le_audio = pc_le;
        self.status.pc_le_blockers = report.adapters.iter().flat_map(|a| a.le_audio_blockers.clone()).collect();
        self.status.le_mode = cfg.le_mode.as_str().into();
        for h in &report.headsets {
            self.apply_le_mode(&dump, &h.address, &h.name, cfg.le_mode, pc_le);
        }
        let mut cands = candidates(&dump, &report.headsets, &cfg);
        for c in cands.iter_mut() {
            if !crate::le::allowed_in_group(cfg.le_mode, pc_le, c.wired, c.profile.as_deref()) {
                c.usable = false;
            }
        }
        let mut outputs: Vec<OutputStatus> = Vec::new();
        let mut wanted: HashMap<String, j1::Output> = HashMap::new();
        for c in &cands {
            outputs.push(OutputStatus {
                label: c.label.clone(),
                name: c.name.clone(),
                key: c.key.clone(),
                enabled: c.enabled,
                codec: c.codec.clone(),
                sink: c.sink.clone(),
                codecs: c.sink.as_deref().map(|sk| bt_codecs(&dump, sk)).unwrap_or_default(),
                offset_ms: cfg.offsets.get(&c.key).copied().unwrap_or(0.0),
                delay_report_ms: c.delay_report_ms,
                le_delay_ms: c.le_delay_ms,
                latency_source: engine::latency_source(
                    c.wired, c.le_delay_ms, c.delay_report_ms, cfg.offsets.get(&c.key).copied().unwrap_or(0.0),
                ).into(),
                ..Default::default()
            });
            if let (true, true, Some(sink)) = (c.enabled, c.usable, &c.sink) {
                if nodes.contains_key(sink) {
                    wanted.insert(c.label.clone(), j1::Output { label: c.label.clone(), description: c.name.clone(), target: sink.clone() });
                }
            }
        }

        // 3. Processus : morts, en trop, manquants, muets
        let mut gone: Vec<String> = Vec::new();
        for (label, p) in self.delays.iter_mut() {
            let node = nodes.get(&j1::delay_node_name(label));
            if let Ok(Some(code)) = p.child.try_wait() {
                log(format!("{label} : processus terminé ({code})"));
                self.status.events.child_exits += 1;
                gone.push(label.clone());
            } else if wanted.get(label).is_none_or(|o| o.target != p.target) {
                log(format!("{label} : retiré du groupe"));
                stop(p);
                gone.push(label.clone());
            } else if p.keep_alive != (cfg.keep_alive && self.ka_ready.contains(label)) {
                log(format!("{label} : maintien actif {}", if p.keep_alive { "coupé" } else { "activé (première lecture terminée)" }));
                stop(p);
                gone.push(label.clone());
            } else if node.is_some() {
                p.node_seen = true;
            } else if p.started.elapsed() > NODE_GRACE {
                log(format!("{label} : nœud absent depuis {} s, relance", NODE_GRACE.as_secs()));
                self.status.events.node_timeouts += 1;
                stop(p);
                gone.push(label.clone());
            }
        }
        for l in gone {
            self.delays.remove(&l);
            self.last_apply.remove(&l);
            self.faded_in.remove(&l);
            self.announced.remove(&l);
            self.ran.remove(&l);
        }
        // Déconnexion (ou changement de cible) : il faudra une nouvelle vraie lecture.
        self.played.retain(|l| wanted.contains_key(l));
        self.ka_ready.retain(|l| wanted.contains_key(l));
        let mut new_labels: Vec<&String> = wanted.keys().filter(|l| !self.delays.contains_key(*l)).collect();
        new_labels.sort();
        for label in new_labels {
            let o = &wanted[label];
            // Délai pas encore calculé : on attend un tour (une seule fois) pour créer le nœud
            // directement avec la bonne valeur.
            let init = match self.last_target.get(label) {
                Some(&d) => d,
                None if self.deferred.insert(label.clone()) => continue,
                None => 0.0,
            };
            let ka = cfg.keep_alive && self.ka_ready.contains(label);
            // Maintien actif voulu mais pas encore de vraie lecture depuis la connexion : le nœud
            // n'est créé que quand une application joue, sinon le reste du groupe (maintenu actif)
            // l'entraînerait et la sortie recevrait du silence dès sa connexion (Buds muets).
            // Exception : une calibration en cours (sink « btsync.calib ») a besoin des nœuds
            // tout de suite, avant de jouer quoi que ce soit.
            if cfg.keep_alive && !ka && !playing && !nodes.contains_key("btsync.calib") {
                continue;
            }
            self.deferred.remove(label);
            if let Some(mut p) = self.spawn(label, j1::gen_delay_conf(o, init, ka), o.target.clone()) {
                p.keep_alive = ka;
                self.delays.insert(label.clone(), p);
            }
        }

        // Sink commun : seulement s'il y a des sorties.
        let mut drop_combine = false;
        if let Some(p) = self.combine.as_mut() {
            if let Ok(Some(code)) = p.child.try_wait() {
                log(format!("sink commun : processus terminé ({code})"));
                self.status.events.child_exits += 1;
                drop_combine = true;
            } else if wanted.is_empty() {
                log("plus aucune sortie : sink commun retiré (repli sur le sink par défaut)");
                stop(p);
                drop_combine = true;
            } else if nodes.contains_key("btsync") {
                p.node_seen = true;
            } else if p.started.elapsed() > NODE_GRACE {
                log("sink commun absent, relance");
                self.status.events.node_timeouts += 1;
                stop(p);
                drop_combine = true;
            }
        }
        if drop_combine {
            self.combine = None;
        }
        if self.combine.is_none() && !wanted.is_empty() {
            self.combine = self.spawn("combine", j1::gen_combine_conf(), "btsync".into());
        }

        // 4. Moteur : latences et délais
        let mut lat: Vec<(String, f64)> = Vec::new();
        for st in outputs.iter_mut() {
            let Some(sink) = &st.sink else { continue };
            let Some((_, _, node)) = nodes.get(sink) else { continue };
            let wired = st.key.starts_with("alsa:");
            let announced = node.pointer("/info/params/Latency").and_then(|p| engine::pw_latency_ms(p, quantum, rate));
            // LE Audio : latences plus courtes possibles (Presentation Delay de 10 à 40 ms).
            let min_ok = if st.le_delay_ms.is_some() { 5.0 } else { MIN_BT_LATENCY_MS };
            let announced = announced.map(|l| engine::effective_latency(l, st.le_delay_ms));
            let l = match announced.filter(|&l| wired || l >= min_ok) {
                Some(l) => {
                    self.known_latency.insert(st.key.clone(), l);
                    l
                }
                // inconnue : dernière valeur valide, sinon on attend (délai actuel conservé)
                None => match self.known_latency.get(&st.key) {
                    Some(&l) => l,
                    None => continue,
                },
            };
            st.pw_latency_ms = Some((l * 10.0).round() / 10.0);
            st.total_latency_ms = Some(((l + st.offset_ms) * 10.0).round() / 10.0);
            if wanted.contains_key(&st.label) {
                lat.push((st.label.clone(), l + st.offset_ms));
            }
        }
        let delays = engine::target_delays(&lat);
        self.last_target.extend(delays.iter().map(|(k, v)| (k.clone(), *v)));
        self.status.announced_latency_ms = lat.iter().map(|x| x.1).reduce(f64::max).map(|m| (m * 10.0).round() / 10.0);

        // 5. Application
        let mut dump_now = dump.clone();
        for st in outputs.iter_mut() {
            let Some(&want) = delays.get(&st.label) else { continue };
            st.delay_ms = Some(want);
            st.pid = self.delays.get(&st.label).map(|p| p.child.id());
            let Some((id, state, _)) = nodes.get(&j1::delay_node_name(&st.label)) else { continue };
            let id = *id;
            st.node_state = state.clone();
            // Sortie qui rejoint une lecture en cours : elle part de 0 et monte, jamais de pic.
            // (Si rien ne joue, le son démarrera normalement avec le flux.)
            if self.faded_in.insert(st.label.clone()) && state.as_deref() == Some("running") {
                set_volume(id, 0.0);
                ramp(id, 0.0, 1.0, FADE_IN);
            }
            if state.as_deref() == Some("running") {
                self.ran.insert(st.label.clone());
            }
            // Vraie lecture vue sur un nœud passif, puis terminée : maintien actif autorisé.
            if self.delays.get(&st.label).is_some_and(|p| !p.keep_alive) {
                if playing && state.as_deref() == Some("running") {
                    self.played.insert(st.label.clone());
                } else if !playing && self.played.contains(&st.label) {
                    self.ka_ready.insert(st.label.clone());
                }
            }
            if !self.ran.contains(&st.label) {
                // Pas encore joué : le délai initial de sa config s'appliquera au premier échantillon.
                continue;
            }
            let current = j1::read_delay_ms(&dump_now, id);
            st.applied_delay_ms = current;

            // Latence annoncée (synchro image) : suit le délai réellement appliqué.
            if let Some(applied) = current {
                if self.announced.get(&st.label).is_none_or(|a| (a - applied).abs() >= 0.05)
                    && pw_cli_set(id, "ProcessLatency", &format!("{{ ns = {} }}", (applied * 1e6) as u64))
                {
                    self.announced.insert(st.label.clone(), applied);
                }
            }
            if !engine::needs_update(current, want) {
                continue;
            }
            if let Some((t, w)) = self.last_apply.get(&st.label) {
                if (*w - want).abs() < engine::HYSTERESIS_MS && t.elapsed() < APPLY_RETRY {
                    continue; // déjà tenté, le nœud n'a peut-être jamais tourné
                }
            }
            let big = current.is_some_and(|c| (c - want).abs() > engine::FADE_ABOVE_MS) && state.as_deref() == Some("running");
            if big {
                ramp(id, 1.0, 0.0, Duration::from_millis(50));
                std::thread::sleep(Duration::from_millis(30));
            }
            let generation = self.mon.as_ref().map(|m| m.generation()).unwrap_or(0);
            let ok = pw_cli_set(id, "Props", &j1::delay_param(want))
                && pw_cli_set(id, "ProcessLatency", &format!("{{ ns = {} }}", (want * 1e6) as u64));
            if ok {
                self.announced.insert(st.label.clone(), want);
            }
            if big {
                ramp(id, 0.0, 1.0, Duration::from_millis(50));
                self.status.events.fades += 1;
            }
            self.last_apply.insert(st.label.clone(), (Instant::now(), want));
            if ok {
                self.status.events.delay_updates += 1;
                log(format!(
                    "{} : délai {:.1} → {want:.1} ms{}",
                    st.label,
                    current.unwrap_or(f64::NAN),
                    if big { " (fondu)" } else { "" }
                ));
            }
            if let Some(mon) = self.mon.as_ref() {
                mon.wait_change(generation, Duration::from_millis(300));
                dump_now = mon.snapshot();
                st.applied_delay_ms = j1::read_delay_ms(&dump_now, id);
            }
        }

        self.status.outputs = outputs;
        self.status.keep_alive = cfg.keep_alive;
        self.status.combine_pid = self.combine.as_ref().map(|p| p.child.id());
    }

    fn publish(&mut self) {
        self.status.updated_unix = now_unix();
        self.status.uptime_s = self.started.elapsed().as_secs();
        let path = status_path();
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_string_pretty(&self.status).unwrap()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Une seule instance par utilisateur (verrou sur un fichier du répertoire d'exécution).
fn lock(rundir: &Path) -> std::fs::File {
    use std::os::fd::AsRawFd;
    let f = std::fs::File::create(rundir.join("btsyncd.lock")).unwrap_or_else(|e| crate::die(format!("verrou : {e}")));
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        crate::die("btsyncd tourne déjà (voir `btsync status`)");
    }
    f
}

pub fn run() -> ! {
    let rundir = runtime_dir();
    std::fs::create_dir_all(&rundir).unwrap_or_else(|e| crate::die(format!("{}: {e}", rundir.display())));
    let _lock = lock(&rundir);
    // Idempotence : un démon précédent tué brutalement a pu laisser des processus.
    let _ = Command::new("pkill").args(["-f", &format!("pipewire -c {}/", rundir.display())]).status();
    // Le graphe J1 manuel utilise les mêmes noms de nœuds : il ne doit pas tourner en même temps.
    let _ = Command::new("pkill").args(["-f", "pipewire -c .*btsync-j1.conf"]).status();

    let mut d = Daemon {
        conn: None,
        mon: None,
        rundir,
        delays: HashMap::new(),
        combine: None,
        spawn_log: HashMap::new(),
        last_apply: HashMap::new(),
        faded_in: HashSet::new(),
        known_latency: HashMap::new(),
        last_target: HashMap::new(),
        announced: HashMap::new(),
        ran: HashSet::new(),
        played: HashSet::new(),
        ka_ready: HashSet::new(),
        le_switch_at: HashMap::new(),
        deferred: HashSet::new(),
        status: Status { pid: std::process::id(), started_unix: now_unix(), ..Default::default() },
        started: Instant::now(),
    };
    log(format!("démarré (pid {}), config : {}", std::process::id(), config_path().display()));
    loop {
        let t0 = Instant::now();
        d.status.last_error = None;
        d.tick();
        d.publish();
        std::thread::sleep(TICK.saturating_sub(t0.elapsed()));
    }
}

pub fn print_status() {
    let Ok(text) = std::fs::read_to_string(status_path()) else {
        crate::die("btsyncd ne tourne pas (aucun état publié)");
    };
    let s: Status = serde_json::from_str(&text).unwrap_or_else(|e| crate::die(format!("état illisible : {e}")));
    let age = now_unix().saturating_sub(s.updated_unix);
    let alive = age <= 5;
    println!(
        "btsyncd pid {}  {}  depuis {} min",
        s.pid,
        if alive { "✅ actif".to_string() } else { format!("❌ muet depuis {age} s") },
        s.uptime_s / 60
    );
    if let Some(l) = s.announced_latency_ms {
        println!(
            "sink « btsync » : latence annoncée {l:.1} ms   liaisons maintenues actives : {}",
            if s.keep_alive { "oui" } else { "non" }
        );
    }
    println!(
        "LE Audio : {}{}",
        if s.le_mode.is_empty() { "auto" } else { &s.le_mode },
        if s.pc_le_audio {
            " (PC compatible)".to_string()
        } else {
            format!(" — PC incompatible : {}", s.pc_le_blockers.first().map(String::as_str).unwrap_or("pas de LE Audio"))
        }
    );
    println!();
    println!("{:<20} {:>6} {:>8} {:>7} {:>8} {:>8}  {:<12} {}", "sortie", "codec", "L_pw", "offset", "délai", "appliqué", "latence", "état");
    for o in &s.outputs {
        let f = |v: Option<f64>| v.map(|v| format!("{v:.1}")).unwrap_or_else(|| "–".into());
        println!(
            "{:<20} {:>6} {:>8} {:>7.1} {:>8} {:>8}  {:<12} {}",
            o.label,
            o.codec.as_deref().unwrap_or("?"),
            f(o.pw_latency_ms),
            o.offset_ms,
            f(o.delay_ms),
            f(o.applied_delay_ms),
            o.latency_source,
            if !o.enabled { "désactivée".into() } else { o.node_state.clone().unwrap_or_else(|| "hors groupe".into()) }
        );
    }
    let e = &s.events;
    println!(
        "\névénements : {} lancements, {} fins de processus, {} nœuds perdus, {} réglages ({} avec fondu), erreurs BlueZ {} / PipeWire {}",
        e.spawns, e.child_exits, e.node_timeouts, e.delay_updates, e.fades, e.bluez_errors, e.pw_errors
    );
    if let Some(err) = s.last_error {
        println!("dernière erreur : {err}");
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn labels_unique() {
        let n = vec!["Buds".to_string(), "Logi".to_string(), "Buds".to_string()];
        assert_eq!(unique_labels(&n), vec!["buds", "logi", "buds-2"]);
    }

    #[test]
    fn wired_outputs_opt_in() {
        // Carte son de ce PC : périphérique 51, port actif « haut-parleurs ».
        let d = serde_json::json!([
            {"id": 51, "type": "PipeWire:Interface:Device", "info": {"props": {"device.api": "alsa"},
              "params": {"Route": [{"direction": "Input", "name": "analog-input-internal-mic"},
                                   {"direction": "Output", "name": "analog-output-speaker", "description": "Haut-parleurs"}]}}},
            {"id": 57, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink", "device.api": "alsa",
              "node.name": "alsa_output.pci-0000_00_1f.3.analog-stereo", "device.id": 51}}},
            {"id": 58, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Source", "device.api": "alsa", "node.name": "alsa_input.x"}}}
        ]);
        assert!(candidates(&d, &[], &Config::default()).is_empty(), "haut-parleurs internes jamais proposés");
        assert_eq!(wired_label("analog-output-headphones"), "pc-casque-jack");
        // Écouteurs USB-C : carte à part, port « headphones », nommés d'après l'appareil.
        let u = serde_json::json!([
            {"id": 60, "type": "PipeWire:Interface:Device", "info": {"props": {"device.api": "alsa"},
              "params": {"Route": [{"direction": "Output", "name": "analog-output-headphones", "description": "Casque audio"}]}}},
            {"id": 151, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink", "device.api": "alsa",
              "device.bus": "usb", "api.alsa.card.name": "BES 3001SP HiFi Audio",
              "node.name": "alsa_output.usb-bestechnic_BES.analog-stereo", "device.id": 60}}}
        ]);
        let c = candidates(&u, &[], &Config::default());
        assert_eq!(c[0].label, "usb-bes-3001sp-hifi-audio");
        assert_eq!(c[0].name, "USB · BES 3001SP HiFi Audio");
        assert!(c[0].wired && !c[0].enabled, "filaire : désactivé par défaut");
        let mut cfg = Config::default();
        cfg.enabled.insert(c[0].key.clone());
        assert!(candidates(&u, &[], &cfg)[0].enabled);
        assert_eq!(c[0].key, "alsa:alsa_output.usb-bestechnic_BES.analog-stereo|analog-output-headphones");
        assert_eq!(wired_label("hdmi-output-0"), "pc-hdmi-0");
    }

    #[test]
    fn profiles() {
        assert!(usable_profile(Some("a2dp-sink")));
        assert!(usable_profile(Some("bap-sink")));
        assert!(!usable_profile(Some("headset-head-unit")));
        assert!(!usable_profile(None));
    }

    #[test]
    fn clock_from_metadata() {
        let d = serde_json::json!([
            {"type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "settings"},
             "metadata": [{"subject": 0, "key": "clock.quantum", "value": 512}, {"subject": 0, "key": "clock.rate", "value": 44100}]}
        ]);
        assert_eq!(clock(&d), (512.0, 44100.0));
        assert_eq!(clock(&serde_json::json!([])), (1024.0, 48000.0));
    }

    #[test]
    fn config_roundtrip() {
        let dir = std::env::temp_dir().join(format!("btsync-test-{}", std::process::id()));
        let p = dir.join("config.json");
        let mut c = Config::default();
        c.offsets.insert("nom:logi z207|sbc".into(), 12.5);
        c.disabled.insert("x|aac".into());
        save_config(&p, &c).unwrap();
        assert_eq!(load_config(&p), c);
        assert_eq!(load_config(&dir.join("absent.json")), Config::default());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
