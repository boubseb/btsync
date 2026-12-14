//! J1 · preuve de concept : un sink virtuel `btsync` qui envoie le même son à chaque sortie
//! Bluetooth, chacune à travers son propre nœud de délai (plugin `delay` intégré à PipeWire),
//! réglable à chaud.
//!
//!   apps ─▶ btsync (combine-stream) ─┬▶ btsync.delay.<a> (filter-chain) ─▶ sink BT a
//!                                    └▶ btsync.delay.<b> (filter-chain) ─▶ sink BT b
//!
//! Le graphe tourne dans un processus PipeWire séparé (`pipewire -c <conf>`) : l'arrêter fait
//! disparaître tous les nœuds btsync, sans toucher à la configuration de l'utilisateur.

use std::process::Command;

/// Délai maximal réservé par nœud (s). Les écarts A2DP dépassent rarement 500 ms.
pub const MAX_DELAY_S: f64 = 1.0;

/// Une sortie à synchroniser.
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    /// Étiquette courte, utilisée dans les noms de nœuds et par `btsync delay`.
    pub label: String,
    pub description: String,
    /// Sink PipeWire cible (celui que voient les applications).
    pub target: String,
}

/// "Galaxy Buds2 Pro" → "galaxy-buds2-pro".
pub fn label_of(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

pub fn delay_node_name(label: &str) -> String {
    format!("btsync.delay.{label}")
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// En-tête d'une configuration autonome pour `pipewire -c` (client du serveur PipeWire).
pub fn conf_header(comment: &str) -> String {
    format!(
        "# {comment}\n\
         context.properties = {{ log.level = 0 }}\n\
         context.spa-libs = {{\n    audio.convert.* = audioconvert/libspa-audioconvert\n    support.*       = support/libspa-support\n}}\n\
         context.modules = [\n\
         \x20   {{ name = libpipewire-module-rt args = {{ }} flags = [ ifexists nofail ] }}\n\
         \x20   {{ name = libpipewire-module-protocol-native }}\n\
         \x20   {{ name = libpipewire-module-client-node }}\n\
         \x20   {{ name = libpipewire-module-adapter }}\n"
    )
}

/// Module filter-chain : un délai stéréo réglable devant le sink Bluetooth d'une sortie.
/// `keep_alive` : le nœud tourne même sans son à jouer, en envoyant du silence. La liaison
/// Bluetooth n'est alors jamais suspendue, et sa latence n'est pas « retirée au sort » à
/// chaque nouvelle lecture (au prix d'un peu de batterie sur les écouteurs).
fn delay_module(o: &Output, initial_ms: f64, keep_alive: bool) -> String {
    let (always, passive, suspend) = if keep_alive {
        ("true", "false", "\n                session.suspend-timeout-seconds = 0")
    } else {
        ("false", "true", "")
    };
    let node = delay_node_name(&o.label);
    format!(
        r#"
    # ── {desc} ──
    {{ name = libpipewire-module-filter-chain
        args = {{
            node.description = {fdesc}
            audio.channels = 2
            audio.position = [ FL FR ]
            filter.graph = {{
                nodes = [
                    {{ type = builtin name = dl label = delay config = {{ "max-delay" = {max} }} control = {{ "Delay (s)" = {init} }} }}
                    {{ type = builtin name = dr label = delay config = {{ "max-delay" = {max} }} control = {{ "Delay (s)" = {init} }} }}
                ]
                inputs  = [ "dl:In" "dr:In" ]
                outputs = [ "dl:Out" "dr:Out" ]
            }}
            capture.props = {{
                node.name = {node}
                # « Internal » : caché des applications et de la liste de sorties de GNOME
                # (pipewire-pulse n'expose que Audio/Sink), comme le nœud réel des casques BT.
                media.class = Audio/Sink/Internal
                priority.session = 0
                btsync.role = delay
                node.always-process = {always}{suspend}
            }}
            playback.props = {{
                node.name = {out}
                target.object = {target}
                node.dont-reconnect = true
                stream.dont-remix = true
                node.passive = {passive}
                node.always-process = {always}{suspend}
            }}
        }}
    }}
"#,
        desc = o.description,
        fdesc = quote(&format!("btsync délai · {}", o.description)),
        max = MAX_DELAY_S,
        init = (initial_ms / 1000.0).clamp(0.0, MAX_DELAY_S),
        node = quote(&node),
        out = quote(&format!("{node}.out")),
        target = quote(&o.target),
    )
}

/// Module combine-stream : le sink `btsync` que choisissent les applications.
/// `node_match` : valeur de `node.name` à apparier (une regex si elle commence par `~`).
fn combine_module(node_matches: &[String]) -> String {
    let rules: Vec<String> = node_matches
        .iter()
        .map(|m| {
            format!(
                "            {{ matches = [ {{ node.name = {} media.class = \"Audio/Sink/Internal\" }} ] actions = {{ create-stream = {{ }} }} }}",
                quote(m)
            )
        })
        .collect();
    format!(
        r#"
    # ── sink commun ──
    {{ name = libpipewire-module-combine-stream
        args = {{
            combine.mode = sink
            node.name = "btsync"
            node.description = "btsync · toutes les sorties Bluetooth"
            combine.latency-compensate = false
            combine.props = {{ audio.position = [ FL FR ] }}
            stream.props = {{ stream.dont-remix = true }}
            stream.rules = [
{rules}
            ]
        }}
    }}
"#,
        rules = rules.join("\n")
    )
}

/// J1 : configuration autonome pour `pipewire -c` (tout le graphe dans un processus).
pub fn gen_conf(outputs: &[Output]) -> String {
    let mut s = conf_header(
        "Généré par `btsync j1-conf` — J1, preuve de concept.\n\
         # Lancer :  pipewire -c <ce fichier>      Arrêter : Ctrl+C (tous les nœuds btsync disparaissent)",
    );
    for o in outputs {
        s += &delay_module(o, 0.0, false);
    }
    let names: Vec<String> = outputs.iter().map(|o| delay_node_name(&o.label)).collect();
    s += &combine_module(&names);
    s += "]\n";
    s
}

/// J2 : configuration d'un seul nœud de délai (un processus par sortie).
/// `initial_ms` : délai dès la création du nœud (sinon 0 jusqu'à sa première lecture).
pub fn gen_delay_conf(o: &Output, initial_ms: f64, keep_alive: bool) -> String {
    let mut s = conf_header(&format!("btsyncd — délai pour {}", o.description));
    s += &delay_module(o, initial_ms, keep_alive);
    s += "]\n";
    s
}

/// J2 : configuration du sink commun, qui s'attache à tout nœud de délai btsync présent ou à venir.
pub fn gen_combine_conf() -> String {
    let mut s = conf_header("btsyncd — sink commun");
    s += &combine_module(&["~btsync\\.delay\\..*".to_string()]);
    s += "]\n";
    s
}

/// Cherche l'id PipeWire d'un nœud de délai btsync à partir d'une étiquette (ou d'un préfixe).
pub fn find_delay_node(dump: &serde_json::Value, wanted: &str) -> Result<(u64, String), String> {
    let mut found = Vec::new();
    for o in dump.as_array().into_iter().flatten() {
        let Some(name) = o.pointer("/info/props/node.name").and_then(|v| v.as_str()) else { continue };
        let Some(label) = name.strip_prefix("btsync.delay.") else { continue };
        if label.ends_with(".out") {
            continue;
        }
        if label == wanted {
            return Ok((o["id"].as_u64().unwrap_or(0), label.to_string()));
        }
        if label.starts_with(wanted) {
            found.push((o["id"].as_u64().unwrap_or(0), label.to_string()));
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(format!("aucun nœud de délai « {wanted} » : le graphe J1 tourne-t-il ? (pipewire -c btsync-j1.conf)")),
        _ => Err(format!(
            "« {wanted} » est ambigu : {}",
            found.iter().map(|(_, l)| l.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Lit le délai (ms) du canal gauche d'un nœud de délai dans une sortie `pw-dump`.
pub fn read_delay_ms(dump: &serde_json::Value, id: u64) -> Option<f64> {
    let node = dump.as_array()?.iter().find(|o| o["id"].as_u64() == Some(id))?;
    for p in node.pointer("/info/params/Props")?.as_array()? {
        let Some(list) = p.get("params").and_then(|v| v.as_array()) else { continue };
        for kv in list.chunks(2) {
            if kv[0].as_str() == Some("dl:Delay (s)") {
                return kv.get(1)?.as_f64().map(|s| s * 1000.0);
            }
        }
    }
    None
}

/// Paramètre `Props` qui règle les deux canaux d'un nœud de délai.
pub fn delay_param(ms: f64) -> String {
    let s = ms / 1000.0;
    format!(r#"{{ params = [ "dl:Delay (s)" {s} "dr:Delay (s)" {s} ] }}"#)
}

/// Règle le délai d'une sortie, en millisecondes, sans couper le son.
pub fn set_delay(wanted: &str, ms: f64) -> Result<String, String> {
    if !(0.0..=MAX_DELAY_S * 1000.0).contains(&ms) {
        return Err(format!("délai hors bornes : 0 à {} ms", MAX_DELAY_S * 1000.0));
    }
    let out = Command::new("pw-dump").output().map_err(|e| format!("pw-dump : {e}"))?;
    let dump: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("pw-dump : {e}"))?;
    let (id, label) = find_delay_node(&dump, wanted)?;
    let st = Command::new("pw-cli")
        .args(["set-param", &id.to_string(), "Props", &delay_param(ms)])
        .output()
        .map_err(|e| format!("pw-cli : {e}"))?;
    if !st.status.success() {
        return Err(format!("pw-cli a échoué : {}", String::from_utf8_lossy(&st.stderr)));
    }
    // Relecture : tant que le nœud n'a jamais tourné, son graphe de filtre n'existe pas et
    // PipeWire accepte la commande sans l'appliquer.
    let out = Command::new("pw-dump").output().map_err(|e| format!("pw-dump : {e}"))?;
    let dump: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("pw-dump : {e}"))?;
    match read_delay_ms(&dump, id) {
        Some(got) if (got - ms).abs() < 0.01 => Ok(label),
        got => Err(format!(
            "{label} : délai non appliqué (lu : {}). Le nœud n'a encore jamais joué de son : \
             lancez une lecture vers « btsync » puis recommencez.",
            got.map(|g| format!("{g} ms")).unwrap_or_else(|| "?".into())
        )),
    }
}

/// Piste de test : un clic bref par seconde (WAV 48 kHz stéréo 16 bits). Un écart entre
/// sorties s'entend comme un clic dédoublé (« flam »).
pub fn click_track(seconds: u32) -> Vec<u8> {
    let rate = 48_000u32;
    let n = rate * seconds;
    let mut pcm = Vec::with_capacity(n as usize * 4);
    for i in 0..n {
        let t = i % rate; // position dans la seconde
        let v = if t < 240 {
            // 5 ms de 2 kHz avec enveloppe décroissante
            let env = 1.0 - t as f64 / 240.0;
            (env * (2.0 * std::f64::consts::PI * 2000.0 * t as f64 / rate as f64).sin() * 0.5 * i16::MAX as f64) as i16
        } else {
            0
        };
        pcm.extend_from_slice(&v.to_le_bytes());
        pcm.extend_from_slice(&v.to_le_bytes());
    }
    let mut w = Vec::with_capacity(44 + pcm.len());
    let data_len = pcm.len() as u32;
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes()); // PCM
    w.extend_from_slice(&2u16.to_le_bytes()); // stéréo
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 4).to_le_bytes());
    w.extend_from_slice(&4u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    w.extend_from_slice(&pcm);
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(label_of("Galaxy Buds2 Pro"), "galaxy-buds2-pro");
        assert_eq!(label_of("  Logi Z207 "), "logi-z207");
        assert_eq!(label_of("Ugreen-40759E"), "ugreen-40759e");
    }

    #[test]
    fn conf_has_one_delay_per_output_and_rules() {
        let outs = vec![
            Output { label: "buds".into(), description: "Buds".into(), target: "bluez_output.AA:BB:CC:DD:EE:01".into() },
            Output { label: "logi".into(), description: "Logi".into(), target: "bluez_output.AA_BB_CC_DD_EE_02.1".into() },
        ];
        let c = gen_conf(&outs);
        assert_eq!(c.matches("libpipewire-module-filter-chain").count(), 2);
        assert_eq!(c.matches("libpipewire-module-combine-stream").count(), 1);
        assert!(c.contains(r#"target.object = "bluez_output.AA:BB:CC:DD:EE:01""#));
        assert!(c.contains(r#"node.name = "btsync.delay.logi" media.class = "Audio/Sink/Internal" } ] actions"#));
        assert_eq!(c.matches('{').count(), c.matches('}').count());
    }

    #[test]
    fn j2_confs() {
        let o = Output { label: "logi".into(), description: "Logi".into(), target: "t".into() };
        let k = gen_delay_conf(&o, 0.0, true);
        assert_eq!(k.matches("node.always-process = true").count(), 2);
        assert!(k.contains("node.passive = false") && k.contains("session.suspend-timeout-seconds = 0"));
        assert_eq!(k.matches('{').count(), k.matches('}').count());
        let d = gen_delay_conf(&o, 43.8, false);
        assert!(d.contains("node.passive = true") && !d.contains("always-process = true"));
        assert_eq!(d.matches(r#""Delay (s)" = 0.0438"#).count(), 2);
        assert_eq!(d.matches("filter-chain").count(), 1);
        assert!(!d.contains("combine-stream"));
        assert_eq!(d.matches('{').count(), d.matches('}').count());
        let c = gen_combine_conf();
        assert!(c.contains(r#"node.name = "~btsync\\.delay\\..*""#));
        assert_eq!(c.matches('{').count(), c.matches('}').count());
    }

    #[test]
    fn find_node() {
        let d = serde_json::json!([
            {"id": 7, "info": {"props": {"node.name": "btsync.delay.galaxy-buds2-pro"}}},
            {"id": 8, "info": {"props": {"node.name": "btsync.delay.galaxy-buds2-pro.out"}}},
            {"id": 9, "info": {"props": {"node.name": "btsync.delay.logi-z207"}}},
        ]);
        assert_eq!(find_delay_node(&d, "galaxy").unwrap(), (7, "galaxy-buds2-pro".into()));
        assert_eq!(find_delay_node(&d, "logi-z207").unwrap().0, 9);
        assert!(find_delay_node(&d, "sony").is_err());
    }

    #[test]
    fn readback() {
        let d = serde_json::json!([
            {"id": 3, "info": {"params": {"Props": [{"volume": 1.0}, {"params": ["dl:Delay (s)", 0.15, "dl:Feedback", 0.0]}]}}},
        ]);
        assert!((read_delay_ms(&d, 3).unwrap() - 150.0).abs() < 1e-9);
        assert_eq!(read_delay_ms(&d, 4), None);
    }

    #[test]
    fn param() {
        assert_eq!(delay_param(120.0), r#"{ params = [ "dl:Delay (s)" 0.12 "dr:Delay (s)" 0.12 ] }"#);
    }

    #[test]
    fn click_wav() {
        let w = click_track(2);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(w.len(), 44 + 48_000 * 2 * 4);
    }
}
