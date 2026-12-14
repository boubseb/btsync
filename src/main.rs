//! btsync — étape 1 : sonde des casques Bluetooth connectés (Linux / BlueZ + PipeWire).
//!
//! Usage :
//!   btsync                       # sonde, affichage lisible
//!   btsync --json                # sonde, sortie JSON (pour la future base de profils)
//!   btsync j1-conf [FICHIER]     # J1 : génère la config du graphe (défaut : btsync-j1.conf)
//!   btsync delay SORTIE MS       # J1 : règle à chaud le délai d'une sortie (étiquette ou préfixe)
//!   btsync click [FICHIER] [S]   # J1 : piste de test, un clic par seconde (défaut : click.wav, 60 s)
//!   btsync daemon                # J2 : démon btsyncd (boucle de réconciliation)
//!   btsync status                # J2 : état du démon
//!   btsync offset SORTIE MS      # J2 : correction de latence pour ce modèle + codec
//!   btsync outputs               # J2 : sorties possibles (Bluetooth + filaires) et leur état
//!   btsync enable|disable SORTIE # J2 : ajoute / retire une sortie du groupe
//!   btsync le auto|force|off      # LE Audio : auto si PC + écouteurs le gèrent ; force (PC ≥ 5.2)
//!   btsync codec SORTIE CODEC    # Bluetooth : codec A2DP (SBC, SBC-XQ, AAC…) de l'appareil
//!   btsync keepalive on|off      # J3 : liaisons Bluetooth jamais suspendues (latence stable)
//!   btsync calibrate [--apply] [--ref SORTIE] [--mic SOURCE] [--warmup S] [--reps N] [--force]
//!                                # J3 : mesure au micro l'écart entre sorties ; --apply enregistre
//!
//! Pour chaque adaptateur on indique s'il peut faire du LE Audio (unicast et broadcast/Auracast),
//! et sinon pourquoi.
//!
//! Pour chaque casque connecté on récupère :
//!   - nom, adresse MAC, Modalias (identifiant constructeur/produit via le profil Device ID)
//!   - s'il annonce LE Audio (services PACS/ASCS) et son groupe coordonné (CSIP, ex. écouteurs G+D)
//!   - chaque transport audio actif, A2DP ou LE Audio :
//!       * A2DP : codec, état, Delay Report (AVDTP 1.3) si le casque l'implémente
//!       * LE Audio : codec LC3 détaillé, Presentation Delay, latence de transport, intervalle,
//!         canal (gauche/droite)
//!   - le nœud PipeWire correspondant (nom du sink, à réutiliser pour le routage)

mod calib;
mod daemon;
mod engine;
mod j1;
mod le;
mod pwmon;

use serde::Serialize;
use std::collections::HashMap;
use std::process::Command;
use zbus::blocking::{Connection, fdo::ObjectManagerProxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

type Props = HashMap<String, OwnedValue>;

// UUID 16 bits utiles (forme 0000xxxx-0000-1000-8000-00805f9b34fb).
const UUID_A2DP_SOURCE: u16 = 0x110A;
const UUID_A2DP_SINK: u16 = 0x110B;
/// UUID que BlueZ utilise pour les endpoints BAP unicast (PAC sink / source).
const UUID_PAC_SINK: u16 = 0x8F96;
const UUID_PAC_SOURCE: u16 = 0x8F98;
/// Basic Audio Announcement / Broadcast Audio Announcement (Auracast).
const UUID_BAA: u16 = 0x1851;
const UUID_BCAA: u16 = 0x1852;
/// Services GATT annoncés par un appareil LE Audio.
const UUID_ASCS: u16 = 0x184E;
const UUID_BASS: u16 = 0x184F;
const UUID_PACS: u16 = 0x1850;

/// Version HCI à partir de laquelle les canaux isochrones (base de LE Audio) existent : 5.2.
const HCI_VERSION_LE_AUDIO: u8 = 0x0B;

#[derive(Serialize, Debug)]
struct Report {
    adapters: Vec<Adapter>,
    headsets: Vec<Headset>,
}

#[derive(Serialize, Debug, Default)]
struct Adapter {
    path: String,
    address: String,
    /// Version Bluetooth du contrôleur (ex. "4.2"), d'après la version HCI.
    bt_version: Option<String>,
    /// BlueZ a des endpoints BAP unicast (PAC sink/source) : LE Audio vers un casque possible.
    le_audio_unicast: bool,
    /// BlueZ a des endpoints broadcast (BAA/BCAA) : Auracast possible.
    le_audio_broadcast: bool,
    /// Publicité étendue (Bluetooth 5) disponible, requise pour émettre en Auracast.
    extended_advertising: bool,
    /// Pourquoi LE Audio n'est pas disponible, le cas échéant.
    le_audio_blockers: Vec<String>,
}

#[derive(Serialize, Debug, Default)]
struct Headset {
    name: String,
    address: String,
    modalias: Option<String>,
    vendor_id: Option<String>,
    product_id: Option<String>,
    /// Le casque annonce les services LE Audio (PACS/ASCS).
    le_audio_capable: bool,
    /// Groupe coordonné CSIP (deux écouteurs G/D = un seul casque logique).
    le_set: Option<String>,
    transports: Vec<Transport>,
    /// Sink PipeWire à viser pour le routage (celui que voient les applications).
    pipewire_sink: Option<String>,
    /// Vrai nœud Bluetooth quand il est caché derrière une loopback WirePlumber.
    pipewire_internal_sink: Option<String>,
    pipewire_codec: Option<String>,
    pipewire_profile: Option<String>,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum TransportKind {
    A2dp,
    LeUnicast,
    LeBroadcast,
    Unknown,
}

#[derive(Serialize, Debug)]
struct Transport {
    path: String,
    kind: TransportKind,
    codec: String,
    state: Option<String>,
    /// A2DP : latence annoncée par le casque (Delay Report), en millisecondes.
    delay_report_ms: Option<f64>,
    volume: Option<u16>,
    /// LE Audio : paramètres QoS du flux isochrone.
    le: Option<LeQos>,
}

#[derive(Serialize, Debug, Default, PartialEq)]
struct LeQos {
    /// Presentation Delay : instant de restitution imposé à tous les récepteurs du groupe (ms).
    presentation_delay_ms: Option<f64>,
    /// Latence de transport maximale du flux isochrone (ms).
    transport_latency_ms: Option<u16>,
    /// Intervalle SDU (µs).
    sdu_interval_us: Option<u32>,
    retransmissions: Option<u8>,
    /// Canal audio (bitmask Audio Location) : "G", "D", "G+D"…
    location: Option<String>,
}

fn get<T: TryFrom<OwnedValue>>(props: &Props, key: &str) -> Option<T> {
    props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| T::try_from(v).ok())
}

fn iface<'a>(ifaces: &'a HashMap<zbus::names::OwnedInterfaceName, Props>, name: &str) -> Option<&'a Props> {
    ifaces.iter().find(|(k, _)| k.as_str() == name).map(|(_, v)| v)
}

/// Extrait la partie 16 bits d'un UUID Bluetooth de base, ex. "0000110b-0000-1000-8000-00805f9b34fb" → 0x110B.
fn uuid16(uuid: &str) -> Option<u16> {
    let u = uuid.to_ascii_lowercase();
    if u.len() == 36 && u.starts_with("0000") && u.ends_with("-0000-1000-8000-00805f9b34fb") {
        u16::from_str_radix(&u[4..8], 16).ok()
    } else {
        None
    }
}

fn has_uuid(uuids: &[String], wanted: &[u16]) -> bool {
    uuids.iter().filter_map(|u| uuid16(u)).any(|u| wanted.contains(&u))
}

fn transport_kind(uuid: Option<&str>) -> TransportKind {
    match uuid.and_then(uuid16) {
        Some(UUID_A2DP_SOURCE | UUID_A2DP_SINK) => TransportKind::A2dp,
        Some(UUID_PAC_SINK | UUID_PAC_SOURCE) => TransportKind::LeUnicast,
        Some(UUID_BAA | UUID_BCAA) => TransportKind::LeBroadcast,
        _ => TransportKind::Unknown,
    }
}

/// Version HCI → version Bluetooth lisible.
fn bt_version_name(hci: u8) -> String {
    match hci {
        0 => "1.0b".into(),
        1 => "1.1".into(),
        2 => "1.2".into(),
        3 => "2.0".into(),
        4 => "2.1".into(),
        5 => "3.0".into(),
        6 => "4.0".into(),
        7 => "4.1".into(),
        8 => "4.2".into(),
        9 => "5.0".into(),
        10 => "5.1".into(),
        11 => "5.2".into(),
        12 => "5.3".into(),
        13 => "5.4".into(),
        14 => "6.0".into(),
        15 => "6.1".into(),
        v => format!("HCI 0x{v:02X}"),
    }
}

/// Traduit l'octet de codec BlueZ (+ configuration pour les codecs « vendor » A2DP).
fn codec_name(codec: u8, config: &[u8]) -> String {
    match codec {
        0x00 => "SBC".into(),
        0x01 => "MPEG-1,2 (MP3)".into(),
        0x02 => "AAC".into(),
        0x06 => "LC3 (LE Audio)".into(),
        0xFF if config.len() >= 6 => {
            let vendor = u32::from_le_bytes([config[0], config[1], config[2], config[3]]);
            let id = u16::from_le_bytes([config[4], config[5]]);
            match (vendor, id) {
                (0x004F, 0x0001) => "aptX".into(),
                (0x00D7, 0x0024) => "aptX HD".into(),
                (0x000A, 0x0002) => "aptX Low Latency".into(),
                (0x012D, 0x00AA) => "LDAC".into(),
                (0x0075, 0x0102) => "Samsung Scalable".into(),
                (0x05F1, 0x1005) => "Opus (PipeWire)".into(),
                _ => format!("vendor 0x{vendor:04X}/0x{id:04X}"),
            }
        }
        other => format!("inconnu (0x{other:02X})"),
    }
}

/// Décrit une configuration LC3 (format LTV de BAP) : fréquence, durée de trame, débit.
fn lc3_details(config: &[u8]) -> Option<String> {
    let (mut rate, mut dur_us, mut octets) = (None, None, None);
    let mut i = 0;
    while i < config.len() {
        let len = config[i] as usize;
        if len == 0 || i + 1 + len > config.len() {
            break;
        }
        let (t, v) = (config[i + 1], &config[i + 2..i + 1 + len]);
        match (t, v) {
            (0x01, [f, ..]) => {
                rate = match f {
                    0x01 => Some(8_000),
                    0x02 => Some(11_025),
                    0x03 => Some(16_000),
                    0x04 => Some(22_050),
                    0x05 => Some(24_000),
                    0x06 => Some(32_000),
                    0x07 => Some(44_100),
                    0x08 => Some(48_000),
                    0x09 => Some(88_200),
                    0x0A => Some(96_000),
                    0x0B => Some(176_400),
                    0x0C => Some(192_000),
                    0x0D => Some(384_000),
                    _ => None,
                }
            }
            (0x02, [d, ..]) => {
                dur_us = match d {
                    0x00 => Some(7_500u32),
                    0x01 => Some(10_000),
                    _ => None,
                }
            }
            (0x04, [a, b, ..]) => octets = Some(u16::from_le_bytes([*a, *b])),
            _ => {}
        }
        i += 1 + len;
    }
    let mut parts = Vec::new();
    if let Some(r) = rate {
        parts.push(format!("{} kHz", r as f64 / 1000.0));
    }
    if let Some(d) = dur_us {
        parts.push(format!("{} ms", d as f64 / 1000.0));
    }
    if let (Some(o), Some(d)) = (octets, dur_us) {
        parts.push(format!("{:.0} kb/s/canal", o as f64 * 8.0 / d as f64 * 1000.0));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Bitmask Audio Location → "G", "D", "G+D"… (on ne nomme que gauche/droite).
fn location_name(loc: u32) -> String {
    let left = loc & 0x1 != 0;
    let right = loc & 0x2 != 0;
    match (left, right) {
        (true, true) => "G+D".into(),
        (true, false) => "G".into(),
        (false, true) => "D".into(),
        _ if loc == 0 => "mono".into(),
        _ => format!("0x{loc:08X}"),
    }
}

/// QoS LE Audio. BlueZ récent : dictionnaire `QoS` ; BlueZ ≤ 5.70 : propriétés à plat
/// (où `Delay` est alors le Presentation Delay en µs, pas un Delay Report A2DP).
fn le_qos(t: &Props) -> LeQos {
    let qos: Option<Props> = get(t, "QoS");
    let src = qos.as_ref().unwrap_or(t);
    let pd_us: Option<u32> = if qos.is_some() { get(src, "PresentationDelay") } else { get(src, "Delay") };
    LeQos {
        presentation_delay_ms: pd_us.map(|d| d as f64 / 1000.0),
        transport_latency_ms: get(src, "Latency"),
        sdu_interval_us: get(src, "Interval"),
        retransmissions: get(src, "Retransmissions"),
        location: get::<u32>(t, "Location").map(location_name),
    }
}

/// Pourquoi un adaptateur ne peut pas faire de LE Audio.
fn le_audio_blockers(hci: Option<u8>, unicast: bool, broadcast: bool, ext_adv: bool) -> Vec<String> {
    let mut why = Vec::new();
    if unicast && broadcast {
        return why;
    }
    if let Some(v) = hci {
        if v < HCI_VERSION_LE_AUDIO {
            why.push(format!(
                "contrôleur Bluetooth {} : LE Audio exige 5.2 ou plus (canaux isochrones) — limite matérielle, \
                 un dongle USB Bluetooth 5.3 la lève",
                bt_version_name(v)
            ));
            return why;
        }
    }
    if !unicast {
        why.push(
            "aucun endpoint BAP unicast dans BlueZ : vérifier le support ISO du noyau, \
             l'option KernelExperimental de /etc/bluetooth/main.conf, et le codec LC3 de PipeWire"
                .into(),
        );
    }
    if !broadcast {
        why.push("aucun endpoint broadcast (BAA/BCAA) dans BlueZ : Auracast indisponible".into());
    }
    if !ext_adv {
        why.push("pas de publicité étendue (Bluetooth 5) : émission Auracast impossible".into());
    }
    why
}

/// Modalias Device ID, ex. "bluetooth:v004Cp200Ed0A01" → (vendor, product).
/// Un Device ID tout à zéro (fréquent sur l'entrée de gamme) est un bouche-trou : on l'ignore.
fn parse_modalias(m: &str) -> (Option<String>, Option<String>) {
    let tail = m.split(':').nth(1).unwrap_or("");
    let v: Option<String> = tail.find('v').map(|i| tail[i + 1..].chars().take(4).collect());
    let p: Option<String> = tail.find('p').map(|i| tail[i + 1..].chars().take(4).collect());
    if v.as_deref() == Some("0000") && p.as_deref() == Some("0000") {
        return (None, None);
    }
    (v, p)
}

#[derive(Debug, Default, Clone, PartialEq)]
struct PwSink {
    /// Sink que voient les applications (cible de routage).
    name: Option<String>,
    /// Vrai nœud A2DP/BAP quand WirePlumber l'a caché derrière une loopback (casques avec micro).
    internal: Option<String>,
    codec: Option<String>,
    profile: Option<String>,
}

/// Associe adresse MAC → sinks PipeWire, à partir de la sortie JSON de `pw-dump`.
///
/// Deux cas coexistent :
///   - enceinte / casque sans micro : un nœud `Audio/Sink` portant `api.bluez5.address` ;
///   - casque avec micro (WirePlumber ≥ 0.5) : le vrai nœud devient `Audio/Sink/Internal`
///     (`api.bluez5.internal`) et les applications voient une loopback `Audio/Sink` sans adresse,
///     rattachée au même `device.id`. Elle permet la bascule A2DP↔HFP sans casser le routage,
///     mais ajoute sa propre latence.
fn parse_pw_sinks(json: &serde_json::Value) -> HashMap<String, PwSink> {
    let objs: Vec<_> = json.as_array().into_iter().flatten().collect();
    let props = |o: &serde_json::Value| o.pointer("/info/props").cloned().unwrap_or_default();
    let str_of = |p: &serde_json::Value, k: &str| p.get(k).and_then(|v| v.as_str()).map(String::from);

    // id du périphérique PipeWire → adresse MAC
    let mut dev_addr: HashMap<u64, String> = HashMap::new();
    for o in &objs {
        let p = props(o);
        if o.get("type").and_then(|t| t.as_str()).is_some_and(|t| t.ends_with(":Device")) {
            if let (Some(id), Some(addr)) = (o.get("id").and_then(|v| v.as_u64()), str_of(&p, "api.bluez5.address")) {
                dev_addr.insert(id, addr.to_uppercase());
            }
        }
    }

    let mut map: HashMap<String, PwSink> = HashMap::new();
    for o in &objs {
        let p = props(o);
        let Some(class) = str_of(&p, "media.class") else { continue };
        if !class.starts_with("Audio/Sink") {
            continue;
        }
        let Some(name) = str_of(&p, "node.name") else { continue };
        let addr = str_of(&p, "api.bluez5.address")
            .map(|a| a.to_uppercase())
            .or_else(|| p.get("device.id").and_then(|v| v.as_u64()).and_then(|id| dev_addr.get(&id).cloned()));
        let Some(addr) = addr else { continue };
        let e = map.entry(addr).or_default();
        let is_real = p.get("api.bluez5.address").is_some();
        if is_real {
            e.codec = str_of(&p, "api.bluez5.codec");
            e.profile = str_of(&p, "api.bluez5.profile");
        }
        if class == "Audio/Sink" {
            e.name = Some(name);
        } else if is_real {
            e.internal = Some(name);
        }
    }
    map
}

fn pipewire_sinks() -> HashMap<String, PwSink> {
    let Ok(out) = Command::new("pw-dump").output() else { return HashMap::new() };
    serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .map(|j| parse_pw_sinks(&j))
        .unwrap_or_default()
}

fn probe() -> zbus::Result<Report> {
    probe_on(&Connection::system()?, &pipewire_sinks())
}

/// Sonde avec une connexion D-Bus existante et des sinks PipeWire déjà lus (utilisé par le démon).
fn probe_on(conn: &Connection, sinks: &HashMap<String, PwSink>) -> zbus::Result<Report> {
    let om = ObjectManagerProxy::builder(conn)
        .destination("org.bluez")?
        .path("/")?
        .build()?;
    let objects = om.get_managed_objects()?;

    // 0. Adaptateurs et capacité LE Audio
    let mut adapters = Vec::new();
    for (path, ifaces) in &objects {
        let Some(a) = iface(ifaces, "org.bluez.Adapter1") else { continue };
        let media_uuids: Vec<String> = iface(ifaces, "org.bluez.Media1")
            .and_then(|m| get(m, "SupportedUUIDs"))
            .unwrap_or_default();
        let ext_adv = iface(ifaces, "org.bluez.LEAdvertisingManager1")
            .and_then(|m| get::<Vec<String>>(m, "SupportedSecondaryChannels"))
            .is_some_and(|c| !c.is_empty());
        let hci: Option<u8> = get(a, "Version");
        let unicast = has_uuid(&media_uuids, &[UUID_PAC_SINK, UUID_PAC_SOURCE]);
        let broadcast = has_uuid(&media_uuids, &[UUID_BAA, UUID_BCAA]);
        adapters.push(Adapter {
            path: path.to_string(),
            address: get(a, "Address").unwrap_or_default(),
            bt_version: hci.map(bt_version_name),
            le_audio_unicast: unicast,
            le_audio_broadcast: broadcast,
            extended_advertising: ext_adv,
            le_audio_blockers: le_audio_blockers(hci, unicast, broadcast, ext_adv),
        });
    }
    adapters.sort_by(|a, b| a.path.cmp(&b.path));

    let mut headsets: HashMap<String, Headset> = HashMap::new();

    // 1. Appareils connectés
    for (path, ifaces) in &objects {
        let Some(dev) = iface(ifaces, "org.bluez.Device1") else { continue };
        if !get::<bool>(dev, "Connected").unwrap_or(false) {
            continue;
        }
        let modalias: Option<String> = get(dev, "Modalias");
        let (vendor_id, product_id) = modalias.as_deref().map(parse_modalias).unwrap_or_default();
        let uuids: Vec<String> = get(dev, "UUIDs").unwrap_or_default();
        let le_set = get::<HashMap<OwnedObjectPath, Props>>(dev, "Sets")
            .and_then(|s| s.into_keys().next())
            .map(|p| p.to_string());
        headsets.insert(
            path.to_string(),
            Headset {
                name: get(dev, "Alias").or_else(|| get(dev, "Name")).unwrap_or_else(|| "?".into()),
                address: get(dev, "Address").unwrap_or_default(),
                modalias,
                vendor_id,
                product_id,
                le_audio_capable: has_uuid(&uuids, &[UUID_PACS, UUID_ASCS, UUID_BASS]),
                le_set,
                ..Default::default()
            },
        );
    }

    // 2. Transports audio (A2DP ou LE Audio) rattachés à ces appareils
    for (path, ifaces) in &objects {
        let Some(t) = iface(ifaces, "org.bluez.MediaTransport1") else { continue };
        let Some(dev_path) = get::<OwnedObjectPath>(t, "Device") else { continue };
        let Some(h) = headsets.get_mut(dev_path.as_str()) else { continue };
        let uuid: Option<String> = get(t, "UUID");
        let mut kind = transport_kind(uuid.as_deref());
        if kind == TransportKind::Unknown && t.contains_key("QoS") {
            kind = TransportKind::LeUnicast;
        }
        let codec: u8 = get(t, "Codec").unwrap_or(0xFE);
        let config: Vec<u8> = get(t, "Configuration").unwrap_or_default();
        let is_le = matches!(kind, TransportKind::LeUnicast | TransportKind::LeBroadcast);
        let codec = match (is_le, codec) {
            (true, 0x06) => match lc3_details(&config) {
                Some(d) => format!("LC3 ({d})"),
                None => "LC3".into(),
            },
            (true, 0xFF) => "vendor (LE Audio)".into(),
            _ => codec_name(codec, &config),
        };
        h.transports.push(Transport {
            path: path.to_string(),
            kind,
            codec,
            state: get(t, "State"),
            // A2DP : BlueZ exprime Delay en unités de 1/10 ms. En LE Audio, Delay a un autre sens.
            delay_report_ms: if is_le { None } else { get::<u16>(t, "Delay").map(|d| d as f64 / 10.0) },
            volume: get(t, "Volume"),
            le: is_le.then(|| le_qos(t)),
        });
    }

    // 3. Nœuds PipeWire
    for h in headsets.values_mut() {
        if let Some(s) = sinks.get(&h.address.to_uppercase()) {
            h.pipewire_sink = s.name.clone().or_else(|| s.internal.clone());
            h.pipewire_internal_sink = s.internal.clone();
            h.pipewire_codec = s.codec.clone();
            h.pipewire_profile = s.profile.clone();
        }
    }

    let mut list: Vec<_> = headsets
        .into_values()
        .filter(|h| !h.transports.is_empty() || h.pipewire_sink.is_some())
        .collect();
    list.sort_by(|a, b| (&a.le_set, &a.name).cmp(&(&b.le_set, &b.name)));
    Ok(Report { adapters, headsets: list })
}

fn yes_no(b: bool) -> &'static str {
    if b { "oui ✅" } else { "non ❌" }
}

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("{msg}");
    std::process::exit(1);
}

fn cmd_j1_conf(path: &str) {
    let report = probe().unwrap_or_else(|e| die(format!("BlueZ : {e}")));
    let outputs: Vec<j1::Output> = report
        .headsets
        .iter()
        .filter_map(|h| {
            Some(j1::Output {
                label: j1::label_of(&h.name),
                description: h.name.clone(),
                target: h.pipewire_sink.clone()?,
            })
        })
        .collect();
    if outputs.len() < 2 {
        die(format!("J1 a besoin d'au moins 2 sorties Bluetooth avec un sink PipeWire (trouvé : {})", outputs.len()));
    }
    std::fs::write(path, j1::gen_conf(&outputs)).unwrap_or_else(|e| die(format!("{path} : {e}")));
    println!("Config écrite : {path}");
    for o in &outputs {
        println!("  {:<20} → {}", o.label, o.target);
    }
    println!("\nLancer le graphe :  pipewire -c \"$(realpath {path})\"");
    println!("Puis jouer vers le sink « btsync » et régler :  btsync delay <sortie> <ms>");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("j1-conf") => return cmd_j1_conf(args.get(1).map(String::as_str).unwrap_or("btsync-j1.conf")),
        Some("delay") => {
            let (Some(who), Some(ms)) = (args.get(1), args.get(2).and_then(|m| m.parse::<f64>().ok())) else {
                die("usage : btsync delay SORTIE MS");
            };
            match j1::set_delay(who, ms) {
                Ok(label) => println!("{label} : délai {ms} ms"),
                Err(e) => die(e),
            }
            return;
        }
        Some("daemon") => daemon::run(),
        Some("status") => return daemon::print_status(),
        Some("outputs") => return daemon::print_outputs(),
        Some("le") => {
            let Some(mode) = args.get(1).and_then(|a| le::LeMode::parse(a)) else {
                die("usage : btsync le auto|force|off");
            };
            daemon::set_le_mode(mode).unwrap_or_else(|e| die(e));
            println!("LE Audio : {}", mode.as_str());
            return;
        }
        Some("keepalive") => {
            let on = match args.get(1).map(String::as_str) {
                Some("on") => true,
                Some("off") => false,
                _ => die("usage : btsync keepalive on|off"),
            };
            daemon::set_keep_alive(on).unwrap_or_else(|e| die(e));
            println!("liaisons maintenues actives : {}", if on { "oui" } else { "non" });
            return;
        }
        Some("calibrate") => {
            let apply = args.iter().any(|a| a == "--apply");
            let reference = args.iter().position(|a| a == "--ref").and_then(|i| args.get(i + 1)).cloned();
            let warmup = args
                .iter()
                .position(|a| a == "--warmup")
                .and_then(|i| args.get(i + 1))
                .and_then(|v| v.parse().ok())
                .unwrap_or(calib::DEFAULT_WARMUP_S);
            let reps = args.iter().position(|a| a == "--reps").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok());
            let force = args.iter().any(|a| a == "--force");
            let mic = args.iter().position(|a| a == "--mic").and_then(|i| args.get(i + 1)).cloned();
            if let Err(e) = calib::run(apply, reference, mic, warmup, reps, force) {
                die(e);
            }
            return;
        }
        Some(cmd @ ("enable" | "disable")) => {
            let Some(who) = args.get(1) else { die(format!("usage : btsync {cmd} SORTIE")) };
            match daemon::set_enabled(who, cmd == "enable") {
                Ok(label) => println!("{label} : {}", if cmd == "enable" { "ajoutée au groupe" } else { "retirée du groupe" }),
                Err(e) => die(e),
            }
            return;
        }
        Some("offset") => {
            let (Some(who), Some(ms)) = (args.get(1), args.get(2).and_then(|m| m.parse::<f64>().ok())) else {
                die("usage : btsync offset SORTIE MS   (MS > 0 : la sortie est plus lente que ne le croit PipeWire)");
            };
            match daemon::set_offset(who, ms) {
                Ok(key) => println!("offset {ms} ms enregistré pour {key}"),
                Err(e) => die(e),
            }
            return;
        }
        Some("codec") => {
            let (Some(who), Some(codec)) = (args.get(1), args.get(2)) else {
                die("usage : btsync codec SORTIE CODEC   (ex. btsync codec galaxy aac ; voir btsync status)");
            };
            match daemon::set_codec(who, codec) {
                Ok(msg) => println!("{msg}"),
                Err(e) => die(e),
            }
            return;
        }
        Some("click") => {
            let path = args.get(1).map(String::as_str).unwrap_or("click.wav");
            let secs = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(60);
            std::fs::write(path, j1::click_track(secs)).unwrap_or_else(|e| die(format!("{path} : {e}")));
            println!("{path} : {secs} s, un clic par seconde. Jouer :  pw-play --target btsync {path}");
            return;
        }
        _ => {}
    }
    let json = args.iter().any(|a| a == "--json");
    let report = match probe() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Impossible d'interroger BlueZ sur le bus système : {e}");
            eprintln!("(bluetoothd tourne-t-il ? `systemctl status bluetooth`)");
            std::process::exit(1);
        }
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return;
    }

    for a in &report.adapters {
        println!(
            "📡 Adaptateur {}  [{}]  Bluetooth {}",
            a.path.rsplit('/').next().unwrap_or(&a.path),
            a.address,
            a.bt_version.as_deref().unwrap_or("?")
        );
        println!("   LE Audio unicast   : {}", yes_no(a.le_audio_unicast));
        println!("   Auracast (broadcast): {}", yes_no(a.le_audio_broadcast && a.extended_advertising));
        for why in &a.le_audio_blockers {
            println!("   ↳ {why}");
        }
        println!();
    }

    if report.headsets.is_empty() {
        println!("Aucun casque audio Bluetooth connecté.");
        return;
    }
    let le_ok = report.adapters.iter().any(|a| a.le_audio_unicast);
    for h in &report.headsets {
        println!("🎧 {}  [{}]", h.name, h.address);
        if let (Some(v), Some(p)) = (&h.vendor_id, &h.product_id) {
            println!("   Device ID     : vendor {v}  product {p}");
        }
        if h.le_audio_capable {
            let note = if le_ok { "" } else { "  (adaptateur incompatible : repli A2DP)" };
            println!("   LE Audio      : annoncé par le casque{note}");
        }
        if let Some(s) = &h.le_set {
            println!("   Groupe CSIP   : {s}");
        }
        if let Some(s) = &h.pipewire_sink {
            let extra: Vec<String> = [h.pipewire_codec.as_ref().map(|c| format!("codec {c}")), h.pipewire_profile.as_ref().map(|p| format!("profil {p}"))]
                .into_iter()
                .flatten()
                .collect();
            let extra = if extra.is_empty() { String::new() } else { format!("  ({})", extra.join(", ")) };
            println!("   Sink PipeWire : {s}{extra}");
            if let Some(i) = &h.pipewire_internal_sink {
                if Some(i) != h.pipewire_sink.as_ref() {
                    println!("   Nœud réel     : {i}  (derrière une loopback WirePlumber, latence en plus)");
                }
            }
        }
        for t in &h.transports {
            let kind = match t.kind {
                TransportKind::A2dp => "A2DP",
                TransportKind::LeUnicast => "LE unicast",
                TransportKind::LeBroadcast => "LE broadcast",
                TransportKind::Unknown => "?",
            };
            println!("   Transport     : [{kind}] {}  état={}", t.codec, t.state.as_deref().unwrap_or("?"));
            match (&t.le, t.delay_report_ms) {
                (Some(q), _) => {
                    match q.presentation_delay_ms {
                        Some(d) => println!("   Presentation  : {d:.1} ms  ✅ délai de restitution commun au groupe"),
                        None => println!("   Presentation  : non fourni"),
                    }
                    if let Some(l) = q.transport_latency_ms {
                        println!("   Latence ISO   : {l} ms (max transport)");
                    }
                    if let Some(loc) = &q.location {
                        println!("   Canal         : {loc}");
                    }
                }
                (None, Some(d)) if d > 0.0 => println!("   Delay Report  : {d:.1} ms  ✅ annoncé par le casque"),
                _ => println!("   Delay Report  : non fourni ❌ (calibration nécessaire)"),
            }
        }
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codecs() {
        assert_eq!(codec_name(0, &[]), "SBC");
        assert_eq!(codec_name(0xFF, &[0x2D, 0x01, 0, 0, 0xAA, 0x00]), "LDAC");
        assert_eq!(codec_name(0xFF, &[0x4F, 0, 0, 0, 0x01, 0x00]), "aptX");
    }

    #[test]
    fn modalias() {
        let (v, p) = parse_modalias("bluetooth:v004Cp200Ed0A01");
        assert_eq!(v.as_deref(), Some("004C"));
        assert_eq!(p.as_deref(), Some("200E"));
    }

    #[test]
    fn modalias_placeholder() {
        assert_eq!(parse_modalias("bluetooth:v0000p0000d0000"), (None, None));
    }

    #[test]
    fn pw_loopback_and_plain_sinks() {
        // Extrait réel de ce PC : Buds2 Pro derrière une loopback, Logi Z207 en sink direct.
        let j = serde_json::json!([
            {"id": 80, "type": "PipeWire:Interface:Device", "info": {"props": {"media.class": "Audio/Device", "api.bluez5.address": "AA:BB:CC:DD:EE:01"}}},
            {"id": 88, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink", "node.name": "bluez_output.AA:BB:CC:DD:EE:01", "device.id": 80}}},
            {"id": 83, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink/Internal", "node.name": "bluez_output.AA_BB_CC_DD_EE_01.1",
                "api.bluez5.address": "AA:BB:CC:DD:EE:01", "api.bluez5.codec": "aac", "api.bluez5.profile": "a2dp-sink", "device.id": 80}}},
            {"id": 106, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink", "node.name": "bluez_output.AA_BB_CC_DD_EE_02.1",
                "api.bluez5.address": "AA:BB:CC:DD:EE:02", "api.bluez5.codec": "sbc", "api.bluez5.profile": "a2dp-sink"}}},
            {"id": 57, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink", "node.name": "alsa_output.pci"}}}
        ]);
        let m = parse_pw_sinks(&j);
        assert_eq!(m.len(), 2);
        let buds = &m["AA:BB:CC:DD:EE:01"];
        assert_eq!(buds.name.as_deref(), Some("bluez_output.AA:BB:CC:DD:EE:01"));
        assert_eq!(buds.internal.as_deref(), Some("bluez_output.AA_BB_CC_DD_EE_01.1"));
        assert_eq!(buds.codec.as_deref(), Some("aac"));
        let logi = &m["AA:BB:CC:DD:EE:02"];
        assert_eq!(logi.name.as_deref(), Some("bluez_output.AA_BB_CC_DD_EE_02.1"));
        assert_eq!(logi.internal, None);
        assert_eq!(logi.codec.as_deref(), Some("sbc"));
    }

    #[test]
    fn uuids() {
        assert_eq!(uuid16("0000110B-0000-1000-8000-00805F9B34FB"), Some(0x110B));
        assert_eq!(uuid16("03b80e5a-ede8-4b33-a751-6ce34ec4c700"), None);
        assert_eq!(transport_kind(Some("0000110b-0000-1000-8000-00805f9b34fb")), TransportKind::A2dp);
        assert_eq!(transport_kind(Some("00008f96-0000-1000-8000-00805f9b34fb")), TransportKind::LeUnicast);
        assert_eq!(transport_kind(Some("00001852-0000-1000-8000-00805f9b34fb")), TransportKind::LeBroadcast);
    }

    #[test]
    fn lc3_48k_10ms() {
        // LTV : fréquence 48 kHz, trame 10 ms, allocation G, 120 octets/trame → 96 kb/s
        let cfg = [0x02, 0x01, 0x08, 0x02, 0x02, 0x01, 0x05, 0x03, 0x01, 0, 0, 0, 0x03, 0x04, 120, 0];
        assert_eq!(lc3_details(&cfg).as_deref(), Some("48 kHz, 10 ms, 96 kb/s/canal"));
        assert_eq!(lc3_details(&[0x05, 0x01]), None); // LTV tronqué : pas de panique
    }

    #[test]
    fn locations() {
        assert_eq!(location_name(1), "G");
        assert_eq!(location_name(2), "D");
        assert_eq!(location_name(3), "G+D");
        assert_eq!(location_name(0), "mono");
    }

    #[test]
    fn blockers() {
        // Ce PC : Intel 8260, HCI 8 (Bluetooth 4.2)
        let why = le_audio_blockers(Some(8), false, false, false);
        assert_eq!(why.len(), 1);
        assert!(why[0].contains("4.2") && why[0].contains("5.2"));
        // Contrôleur récent mais BlueZ sans endpoint BAP
        let why = le_audio_blockers(Some(12), false, true, true);
        assert!(why[0].contains("BAP"));
        // Tout est là
        assert!(le_audio_blockers(Some(12), true, true, true).is_empty());
    }
}
