//! J3 · calibration acoustique au micro du PC.
//!
//! Principe : on mesure l'écart d'arrivée ENTRE sorties, pas la latence absolue de chacune.
//! Un seul flux multicanal (sink temporaire `btsync.calib`, combine-stream avec
//! `combine.audio.position`) envoie un signal différent à chaque nœud de délai : les émissions
//! sont donc alignées à l'échantillon près, et l'instant inconnu où l'enregistrement démarre
//! s'annule dans les différences.
//!
//! Signal : sortie i → chirp dans sa propre bande (montant pour i pair, descendant pour i impair),
//! émis à des instants décalés, répété 5 fois. Analyse : corrélation croisée FFT avec chaque
//! chirp, puis « repliement » des 5 répétitions (somme aux instants d'émission connus) pour
//! trouver l'arrivée de façon robuste ; chaque répétition est ensuite mesurée seule pour
//! contrôler la dispersion.
//!
//! Comme les nœuds de délai sont dans le chemin, la mesure donne l'erreur RÉSIDUELLE des délais
//! actuels : si tout est bien calibré, toutes les sorties arrivent en même temps.

use crate::daemon;
use realfft::RealFftPlanner;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const RATE: u32 = 48_000;
pub const MAX_OUTPUTS: usize = 4;

/// Bandes de fréquence par sortie (Hz). Les sorties sont listées Bluetooth d'abord : elles
/// reçoivent les bandes hautes, où le bruit d'une pièce (voix, ventilation) est le plus faible
/// (mesuré ici : ~20 dB de moins à 4 kHz qu'à 1,5 kHz). Les sorties filaires, posées contre le
/// micro et fortes, prennent les bandes basses.
const BANDS: [(f64, f64); MAX_OUTPUTS] = [(3800.0, 5000.0), (5200.0, 6400.0), (2400.0, 3600.0), (1000.0, 2200.0)];

/// Début d'enregistrement ignoré (clic de démarrage du micro).
const SKIP_START_S: f64 = 0.8;
/// Zone de réverbération après le son direct, exclue de la recherche du « second pic » :
/// les réflexions de la pièce y arrivent aussi fortes que le son direct.
const REVERB_MS: f64 = 80.0;
/// Le son direct est le premier pic atteignant cette fraction du maximum.
const DIRECT_FRACTION: f32 = 0.5;

/// Pente maximale des arrivées au fil des répétitions : au-delà, la latence de la sortie
/// bouge encore pendant la mesure.
pub const MAX_DRIFT_MS_PER_S: f64 = 0.3;
/// Préchauffage par défaut avant les chirps.
pub const DEFAULT_WARMUP_S: f64 = 8.0;

/// Mesure rejetée si le pic principal n'est pas au moins 3 fois plus haut que le second…
pub const MIN_PEAK_RATIO: f64 = 3.0;
/// … ou si l'écart-type entre répétitions dépasse 2 ms.
pub const MAX_STD_MS: f64 = 2.0;
/// Certains écouteurs (Galaxy Buds2 Pro) font varier leur latence de quelques ms en continu.
/// Si le signal est net et que la variation reste sous ±15 ms, on retient la médiane et on
/// annonce une synchro approximative plutôt que de tout rejeter.
pub const APPROX_MAX_WANDER_MS: f64 = 15.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    pub outputs: usize,
    pub reps: usize,
    /// Silence initial : réveil des liaisons Bluetooth suspendues.
    pub lead_s: f64,
    /// Intervalle entre deux émissions.
    pub slot_s: f64,
    pub chirp_s: f64,
    pub tail_s: f64,
    pub amplitude: f64,
}

impl Plan {
    /// `warmup_s` : temps laissé aux sorties pour stabiliser leur latence après le début du
    /// flux (mesuré ici : les Buds2 Pro dérivent encore de ~1,5 ms/s pendant les premières
    /// secondes, le Logi saute de 35 ms au début).
    pub fn new(outputs: usize, warmup_s: f64) -> Self {
        Plan { outputs, reps: 6, lead_s: warmup_s.max(1.5), slot_s: 0.6, chirp_s: 0.25, tail_s: 1.0, amplitude: 0.5 }
    }

    /// Instant d'émission (échantillons) de la répétition r sur la sortie i.
    pub fn emission(&self, i: usize, r: usize) -> usize {
        ((self.lead_s + ((r * self.outputs + i) as f64) * self.slot_s) * RATE as f64).round() as usize
    }

    pub fn total_samples(&self) -> usize {
        self.emission(self.outputs - 1, self.reps - 1) + ((self.chirp_s + self.tail_s) * RATE as f64) as usize
    }

    pub fn duration_s(&self) -> f64 {
        self.total_samples() as f64 / RATE as f64
    }
}

/// Chirp linéaire de f0 à f1, avec 5 ms de fondu à chaque bout.
pub fn chirp(f0: f64, f1: f64, dur_s: f64, amp: f64) -> Vec<f32> {
    let n = (dur_s * RATE as f64) as usize;
    let fade = (0.005 * RATE as f64) as usize;
    let k = (f1 - f0) / dur_s;
    (0..n)
        .map(|i| {
            let t = i as f64 / RATE as f64;
            let phase = 2.0 * std::f64::consts::PI * (f0 * t + 0.5 * k * t * t);
            let w = if i < fade {
                0.5 - 0.5 * (std::f64::consts::PI * i as f64 / fade as f64).cos()
            } else if i >= n - fade {
                0.5 - 0.5 * (std::f64::consts::PI * (n - 1 - i) as f64 / fade as f64).cos()
            } else {
                1.0
            };
            (amp * w * phase.sin()) as f32
        })
        .collect()
}

/// Chirp propre à la sortie i.
pub fn chirp_for(i: usize, plan: &Plan) -> Vec<f32> {
    let (lo, hi) = BANDS[i];
    if i % 2 == 0 { chirp(lo, hi, plan.chirp_s, plan.amplitude) } else { chirp(hi, lo, plan.chirp_s, plan.amplitude) }
}

/// Signal de calibration : un canal par sortie.
pub fn render(plan: &Plan) -> Vec<Vec<f32>> {
    let mut chans = vec![vec![0f32; plan.total_samples()]; plan.outputs];
    for (i, ch) in chans.iter_mut().enumerate() {
        let c = chirp_for(i, plan);
        for r in 0..plan.reps {
            let e = plan.emission(i, r);
            ch[e..e + c.len()].copy_from_slice(&c);
        }
    }
    chans
}

/// WAV PCM 16 bits entrelacé.
pub fn wav_s16(chans: &[Vec<f32>]) -> Vec<u8> {
    let n = chans.first().map_or(0, |c| c.len());
    let nch = chans.len() as u16;
    let data_len = (n * chans.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&nch.to_le_bytes());
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * nch as u32 * 2).to_le_bytes());
    w.extend_from_slice(&(nch * 2).to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for s in 0..n {
        for c in chans {
            let v = (c[s].clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            w.extend_from_slice(&v.to_le_bytes());
        }
    }
    w
}

/// Lit le premier canal d'un WAV PCM 16 bits. Tolère un en-tête dont la taille de données
/// n'a pas été mise à jour (enregistrement interrompu) : on prend alors tout ce qui suit.
pub fn read_wav_mono(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let (mut pos, mut channels, mut bits) = (12usize, 1usize, 16u16);
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= bytes.len() {
            channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]) as usize;
            bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
        } else if id == b"data" {
            if bits != 16 || channels == 0 {
                return None;
            }
            let end = if len == 0 || body + len > bytes.len() { bytes.len() } else { body + len };
            let frame = 2 * channels;
            return Some(
                bytes[body..end]
                    .chunks_exact(frame)
                    .map(|f| i16::from_le_bytes([f[0], f[1]]) as f32 / i16::MAX as f32)
                    .collect(),
            );
        }
        pos = body + len + (len & 1);
    }
    None
}

/// Enveloppe de la corrélation croisée de x avec le gabarit t, pour les décalages k ≥ 0 :
/// |c[k] + j·H(c)[k]| avec c[k] = Σ x[n + k]·t[n] et H la transformée de Hilbert.
/// L'enveloppe gomme l'oscillation à la fréquence porteuse : un pic par arrivée.
pub fn xcorr_env(x: &[f32], t: &[f32]) -> Vec<f32> {
    let n = (x.len() + t.len()).next_power_of_two();
    let mut planner = RealFftPlanner::<f32>::new();
    let fwd = planner.plan_fft_forward(n);
    let inv = planner.plan_fft_inverse(n);
    let mut a = vec![0f32; n];
    a[..x.len()].copy_from_slice(x);
    let mut b = vec![0f32; n];
    b[..t.len()].copy_from_slice(t);
    let mut fa = fwd.make_output_vec();
    let mut fb = fwd.make_output_vec();
    fwd.process(&mut a, &mut fa).unwrap();
    fwd.process(&mut b, &mut fb).unwrap();
    for (p, q) in fa.iter_mut().zip(&fb) {
        *p *= q.conj();
    }
    let last = fa.len() - 1;
    // partie en quadrature : spectre × (−j), DC et Nyquist à zéro
    let mut fh: Vec<_> = fa.iter().map(|v| realfft::num_complex::Complex::new(v.im, -v.re)).collect();
    fh[0] = Default::default();
    fh[last] = Default::default();
    fa[0].im = 0.0;
    fa[last].im = 0.0;
    let mut c = inv.make_output_vec();
    let mut h = inv.make_output_vec();
    inv.process(&mut fa, &mut c).unwrap();
    inv.process(&mut fh, &mut h).unwrap();
    (0..x.len()).map(|k| (c[k].hypot(h[k])) / n as f32).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Measure {
    /// Instant d'arrivée relatif (ms), à une constante commune près.
    pub arrival_ms: f64,
    pub std_ms: f64,
    pub peak_ratio: f64,
    pub per_rep_ms: Vec<f64>,
    /// Pente des arrivées au fil des répétitions (ms par seconde).
    pub drift_ms_per_s: f64,
    pub valid: bool,
}

/// Pente (ms/s) d'une suite de mesures espacées de `period_s` secondes (moindres carrés).
pub fn slope(values: &[f64], period_s: f64) -> f64 {
    let n = values.len() as f64;
    if values.len() < 2 {
        return 0.0;
    }
    let tm = (n - 1.0) / 2.0;
    let vm = values.iter().sum::<f64>() / n;
    let num: f64 = values.iter().enumerate().map(|(i, v)| (i as f64 - tm) * (v - vm)).sum();
    let den: f64 = (0..values.len()).map(|i| (i as f64 - tm).powi(2)).sum();
    num / den / period_s
}

/// Maximum local glissant (rayon r) : tolère une petite gigue entre répétitions.
fn running_max(c: &[f32], r: usize) -> Vec<f32> {
    let mut out = vec![0f32; c.len()];
    let mut dq: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    for i in 0..c.len() + r {
        if i < c.len() {
            while dq.back().is_some_and(|&j| c[j] <= c[i]) {
                dq.pop_back();
            }
            dq.push_back(i);
        }
        if i >= r {
            let center = i - r;
            while dq.front().is_some_and(|&j| j + 2 * r < i) {
                dq.pop_front();
            }
            if center < c.len() {
                out[center] = dq.front().map_or(0.0, |&j| c[j]);
            }
        }
    }
    out
}

fn argmax(c: &[f32], lo: usize, hi: usize) -> Option<(usize, f32)> {
    let hi = hi.min(c.len());
    (lo < hi).then(|| (lo..hi).map(|k| (k, c[k])).fold((lo, f32::MIN), |a, b| if b.1 > a.1 { b } else { a }))
}

/// Mesure l'arrivée de chaque sortie dans l'enregistrement `x`.
/// `max_lag_s` : décalage maximal entre le début de l'enregistrement et l'arrivée.
pub fn analyze(x: &[f32], plan: &Plan, max_lag_s: f64) -> Vec<Measure> {
    let max_lag = (max_lag_s * RATE as f64) as usize;
    let ms = |v: f64| (v * RATE as f64 / 1000.0) as usize;
    let jitter = ms(1.0);
    let search = ms(20.0); // autour de l'arrivée repliée
    let before = ms(5.0); // tolérance avant le son direct
    let reverb = ms(REVERB_MS);
    let window = ms(300.0); // zone de recherche du second pic
    let mut out = Vec::new();
    for i in 0..plan.outputs {
        let c = xcorr_env(x, &chirp_for(i, plan));
        let cm = running_max(&c, jitter);
        // Repliement : S(τ) = Σ_r cm[τ + e_r]
        let em: Vec<usize> = (0..plan.reps).map(|r| plan.emission(i, r)).collect();
        let best = (0..max_lag)
            .map(|tau| (tau, em.iter().map(|&e| cm.get(tau + e).copied().unwrap_or(0.0)).sum::<f32>()))
            .fold((0usize, f32::MIN), |a, b| if b.1 > a.1 { b } else { a });
        let tau = best.0;
        let mut per_rep = Vec::new();
        let mut ratios = Vec::new();
        for &e in &em {
            let center = tau + e;
            let Some((kmax, peak)) = argmax(&c, center.saturating_sub(search), center + search) else { continue };
            // Son direct : premier maximum local qui atteint la moitié du pic (les réflexions
            // arrivent après, parfois plus fortes).
            let lo = kmax.saturating_sub(search);
            let k = (lo.max(1)..=kmax)
                .find(|&j| c[j] >= DIRECT_FRACTION * peak && c[j] >= c[j - 1] && j + 1 < c.len() && c[j] >= c[j + 1])
                .unwrap_or(kmax);
            if k < e {
                continue;
            }
            per_rep.push((k - e) as f64 * 1000.0 / RATE as f64);
            // Second pic : hors du son direct et de la réverbération qui le suit.
            let second = (k.saturating_sub(window)..(k + window).min(c.len()))
                .filter(|&j| j + before < k || j > k + reverb)
                .map(|j| c[j])
                .fold(0f32, f32::max);
            ratios.push(if second > 0.0 { (peak / second) as f64 } else { f64::INFINITY });
        }
        let n = per_rep.len().max(1) as f64;
        let mean = per_rep.iter().sum::<f64>() / n;
        let std = (per_rep.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt();
        let mut sorted = per_rep.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let median = sorted.get(sorted.len() / 2).copied().unwrap_or(f64::NAN);
        ratios.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let ratio = ratios.get(ratios.len() / 2).copied().unwrap_or(0.0);
        out.push(Measure {
            arrival_ms: median,
            std_ms: std,
            peak_ratio: ratio,
            drift_ms_per_s: slope(&per_rep, plan.slot_s * plan.outputs as f64),
            valid: per_rep.len() == plan.reps
                && ratio >= MIN_PEAK_RATIO
                && std <= MAX_STD_MS
                && slope(&per_rep, plan.slot_s * plan.outputs as f64).abs() <= MAX_DRIFT_MS_PER_S,
            per_rep_ms: per_rep,
        });
    }
    out
}

/// Nouveaux offsets : une sortie qui arrive r ms plus tard que la référence est plus lente que
/// prévu, donc son offset augmente de r. Référence : la sortie `reference` si donnée (son offset
/// ne bouge pas, ex. haut-parleurs du PC dont la latence est bien connue), sinon la moyenne.
pub fn new_offsets(arrivals: &[f64], current: &[f64], reference: Option<usize>) -> Vec<f64> {
    let refv = match reference {
        Some(r) => arrivals[r],
        None => arrivals.iter().sum::<f64>() / arrivals.len() as f64,
    };
    arrivals
        .iter()
        .zip(current)
        .map(|(a, o)| ((o + (a - refv)) * 10.0).round() / 10.0)
        .collect()
}

// ── Orchestration ───────────────────────────────────────────────────────────

fn spawn_with_pdeathsig(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    cmd.spawn()
}

fn calib_conf(delay_nodes: &[String]) -> String {
    let pos: Vec<String> = (0..delay_nodes.len()).map(|i| format!("AUX{i}")).collect();
    let rules: Vec<String> = delay_nodes
        .iter()
        .enumerate()
        .map(|(i, n)| {
            format!(
                "            {{ matches = [ {{ node.name = \"{n}\" media.class = \"Audio/Sink/Internal\" }} ] \
                 actions = {{ create-stream = {{ combine.audio.position = [ AUX{i} AUX{i} ] audio.position = [ FL FR ] }} }} }}"
            )
        })
        .collect();
    format!(
        "{}\n    {{ name = libpipewire-module-combine-stream\n        args = {{\n            combine.mode = sink\n            \
         node.name = \"btsync.calib\"\n            node.description = \"btsync · calibration\"\n            \
         combine.latency-compensate = false\n            combine.props = {{ audio.channels = {n} audio.position = [ {pos} ] }}\n            \
         stream.props = {{ stream.dont-remix = true }}\n            stream.rules = [\n{rules}\n            ]\n        }}\n    }}\n]\n",
        j1::conf_header("btsync calibrate — sink temporaire"),
        n = delay_nodes.len(),
        pos = pos.join(" "),
        rules = rules.join("\n")
    )
}

use crate::j1;

fn pw_dump() -> Result<serde_json::Value, String> {
    let out = Command::new("pw-dump").output().map_err(|e| format!("pw-dump : {e}"))?;
    serde_json::from_slice(&out.stdout).map_err(|e| format!("pw-dump : {e}"))
}

fn node_names(dump: &serde_json::Value) -> Vec<(String, serde_json::Value)> {
    dump.as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| Some((o.pointer("/info/props/node.name")?.as_str()?.to_string(), o.pointer("/info/props")?.clone())))
        .collect()
}

/// Micro interne : première source ALSA (jamais la source Bluetooth, qui ferait basculer le
/// casque en HFP).
fn internal_mic(dump: &serde_json::Value) -> Option<String> {
    let alsa: Vec<(String, serde_json::Value)> = node_names(dump)
        .into_iter()
        .filter(|(_, p)| {
            p.get("media.class").and_then(|v| v.as_str()) == Some("Audio/Source")
                && p.get("device.api").and_then(|v| v.as_str()) == Some("alsa")
        })
        .collect();
    // Micro de la carte son du PC (intégré ou jack) d'abord, plutôt que celui d'un casque USB :
    // collé au haut-parleur du casque, il entend mal les autres sorties.
    let builtin = alsa.iter().find(|(_, p)| p.get("device.bus").and_then(|v| v.as_str()) != Some("usb"));
    builtin.or(alsa.first()).map(|(n, _)| n.clone())
}

/// Micro choisi (`--mic`) : une source audio existante, jamais un micro Bluetooth (le casque
/// basculerait en HFP et sa latence ne serait plus celle de la lecture normale).
fn check_mic(dump: &serde_json::Value, name: &str) -> Result<String, String> {
    let (_, p) = node_names(dump)
        .into_iter()
        .find(|(n, p)| n == name && p.get("media.class").and_then(|v| v.as_str()) == Some("Audio/Source"))
        .ok_or(format!("micro « {name} » introuvable (voir pw-dump, media.class = Audio/Source)"))?;
    if p.get("device.api").and_then(|v| v.as_str()) == Some("bluez5") || name.starts_with("bluez_") {
        return Err(format!("« {name} » est un micro Bluetooth : il ferait passer le casque en mode appel (HFP)"));
    }
    Ok(name.to_string())
}

fn bt_profiles(dump: &serde_json::Value) -> Vec<(String, String)> {
    node_names(dump)
        .into_iter()
        .filter_map(|(_, p)| Some((p.get("api.bluez5.address")?.as_str()?.to_string(), p.get("api.bluez5.profile")?.as_str()?.to_string())))
        .collect()
}

pub fn run(apply: bool, reference: Option<String>, mic: Option<String>, warmup_s: f64, reps: Option<usize>, force: bool) -> Result<(), String> {
    // 1. Sorties du groupe, d'après le démon
    let text = std::fs::read_to_string(daemon::status_path()).map_err(|_| "btsyncd ne tourne pas : lancez `btsync daemon`".to_string())?;
    let status: daemon::Status = serde_json::from_str(&text).map_err(|e| format!("état illisible : {e}"))?;
    // Sorties activées et branchées. Pas besoin qu'elles aient déjà un nœud ou un délai : le
    // sink de calibration compte comme une lecture, le démon crée leurs nœuds pendant le
    // préchauffage (utile quand les liaisons maintenues attendent une première lecture).
    let outs: Vec<daemon::OutputStatus> = status.outputs.into_iter().filter(|o| o.enabled && o.sink.is_some()).collect();
    if outs.len() < 2 {
        return Err(format!("il faut au moins 2 sorties dans le groupe (actuellement {})", outs.len()));
    }
    if outs.iter().all(|o| crate::engine::source_is_known(&o.latency_source)) && !force {
        return Err("toutes les sorties ont une latence connue (filaire, LE Audio ou Delay Report) : \
                    la calibration au micro est inutile (ajoutez --force pour mesurer quand même)"
            .into());
    }
    if outs.len() > MAX_OUTPUTS {
        return Err(format!("{} sorties : la calibration en gère {MAX_OUTPUTS} à la fois", outs.len()));
    }
    let ref_idx = match &reference {
        Some(r) => Some(outs.iter().position(|o| o.label.starts_with(r.as_str())).ok_or(format!("référence « {r} » absente du groupe"))?),
        // Par défaut : une sortie filaire (latence connue), sinon une sortie déjà calibrée, pour
        // ne pas décaler les autres appareils calibrés avec elle (offsets relatifs entre eux).
        // Par défaut, la sortie dont la latence est la plus sûre : filaire, puis LE Audio ou
        // Delay Report (annoncée par l'appareil), puis une sortie déjà calibrée. Ainsi les
        // autres sont calées sur elle sans décaler les appareils calibrés avec elle.
        None => ["filaire", "le-audio", "delay-report", "calibrée"]
            .iter()
            .find_map(|src| outs.iter().position(|o| o.latency_source == *src))
            .or_else(|| outs.iter().position(|o| o.key.starts_with("alsa:"))),
    };

    let dump = pw_dump()?;
    let mic = match mic {
        Some(m) => check_mic(&dump, &m)?,
        None => internal_mic(&dump).ok_or("aucun micro interne (source ALSA) trouvé")?,
    };
    let profiles_before = bt_profiles(&dump);
    let mut plan = Plan::new(outs.len(), warmup_s);
    if let Some(r) = reps {
        plan.reps = r.clamp(2, 200);
    }

    println!("Calibration de {} sorties ({:.0} s), micro : {mic}", outs.len(), plan.duration_s());
    for (i, o) in outs.iter().enumerate() {
        let (lo, hi) = BANDS[i];
        println!("  {:<20} chirp {:.1}–{:.1} kHz", o.label, lo / 1000.0, hi / 1000.0);
    }
    println!("Posez chaque sortie près du micro du PC. Préchauffage : {:.0} s de silence avant les chirps.\n", plan.lead_s);

    // 2. Sink temporaire + signal
    let dir = daemon::runtime_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let conf = dir.join("calib.conf");
    let sig = dir.join("calib-signal.wav");
    let rec = dir.join("calib-record.wav");
    let delay_nodes: Vec<String> = outs.iter().map(|o| j1::delay_node_name(&o.label)).collect();
    std::fs::write(&conf, calib_conf(&delay_nodes)).map_err(|e| e.to_string())?;
    std::fs::write(&sig, wav_s16(&render(&plan))).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&rec);

    let mut sink = spawn_with_pdeathsig(Command::new("pipewire").arg("-c").arg(&conf).stdout(Stdio::null()).stderr(Stdio::null()))
        .map_err(|e| format!("pipewire : {e}"))?;
    let result = (|| -> Result<Vec<f32>, String> {
        let t = Instant::now();
        loop {
            let d = pw_dump()?;
            let names: Vec<String> = node_names(&d).into_iter().map(|(n, _)| n).collect();
            let linked = names.iter().filter(|n| n.starts_with("output.btsync.calib_")).count();
            if names.iter().any(|n| n == "btsync.calib") && linked >= outs.len() {
                break;
            }
            // Le démon peut devoir créer les nœuds de retard (un ou deux tours de boucle).
            if t.elapsed() > Duration::from_secs(15) {
                return Err("le sink de calibration ne s'est pas relié aux sorties".into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let mut recorder = spawn_with_pdeathsig(
            Command::new("pw-record")
                .args(["--target", &mic, "--rate", "48000", "--channels", "1", "--format", "s16"])
                .arg(&rec)
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .map_err(|e| format!("pw-record : {e}"))?;
        std::thread::sleep(Duration::from_millis(500));
        let map: Vec<String> = (0..outs.len()).map(|i| format!("AUX{i}")).collect();
        let play = Command::new("pw-play")
            .args(["--target", "btsync.calib", "--channel-map", &map.join(",")])
            .arg(&sig)
            .status()
            .map_err(|e| format!("pw-play : {e}"));
        std::thread::sleep(Duration::from_millis(800));
        unsafe { libc::kill(recorder.id() as i32, libc::SIGINT) };
        let _ = recorder.wait();
        play?;
        let bytes = std::fs::read(&rec).map_err(|e| format!("{} : {e}", rec.display()))?;
        read_wav_mono(&bytes).ok_or("enregistrement illisible".into())
    })();
    let _ = sink.kill();
    let _ = sink.wait();
    let mut x = result?;
    // clic de démarrage du micro : ignoré
    for v in x.iter_mut().take((SKIP_START_S * RATE as f64) as usize) {
        *v = 0.0;
    }

    // 3. Contrôles
    if let Ok(d) = pw_dump() {
        for (addr, p) in bt_profiles(&d) {
            let was = profiles_before.iter().find(|(a, _)| *a == addr).map(|(_, p)| p.as_str());
            if was.is_some_and(|w| w != p) {
                println!("⚠ {addr} est passé de {} à {p} pendant la mesure", was.unwrap());
            }
        }
    }
    let peak = x.iter().fold(0f32, |m, v| m.max(v.abs()));
    let rms = (x.iter().map(|v| (v * v) as f64).sum::<f64>() / x.len().max(1) as f64).sqrt();
    println!("Enregistrement : {:.1} s, crête {:.0} dBFS, moyenne {:.0} dBFS", x.len() as f64 / RATE as f64, 20.0 * (peak as f64).log10(), 20.0 * rms.log10());
    if peak < 0.005 {
        return Err("micro quasi muet : vérifiez son volume (Paramètres › Son › Entrée)".into());
    }
    if peak > 0.98 {
        println!("⚠ l'enregistrement sature : baissez le volume des sorties");
    }

    // 4. Analyse
    let m = analyze(&x, &plan, 4.0);
    let arrivals: Vec<f64> = m.iter().map(|v| v.arrival_ms).collect();
    let min = arrivals.iter().cloned().fold(f64::INFINITY, f64::min);
    println!("\n{:<20} {:>9} {:>9} {:>8}  verdict", "sortie", "arrivée", "écart-t.", "pic/2nd");
    for (o, v) in outs.iter().zip(&m) {
        println!(
            "{:<20} {:>+8.1}ms {:>7.2}ms {:>8.1}  {}",
            o.label,
            v.arrival_ms - min,
            v.std_ms,
            v.peak_ratio,
            if v.valid {
                "✅".to_string()
            } else if v.peak_ratio < MIN_PEAK_RATIO {
                format!("❌ signal trop faible : rapprochez « {} » du micro", o.name)
            } else if v.drift_ms_per_s.abs() > MAX_DRIFT_MS_PER_S {
                format!("❌ latence qui dérive ({:+.2} ms/s) : allongez le préchauffage (--warmup)", v.drift_ms_per_s)
            } else {
                "❌ mesure instable".to_string()
            }
        );
    }
    let spread = arrivals.iter().cloned().fold(f64::NEG_INFINITY, f64::max) - min;
    println!("\nÉcart entre sorties avec les délais actuels : {spread:.1} ms");
    println!("Détail par répétition (ms, relatif à la 1re mesure de chaque sortie) :");
    for (o, v) in outs.iter().zip(&m) {
        let first = v.per_rep_ms.first().copied().unwrap_or(0.0);
        let reps: Vec<String> = v.per_rep_ms.iter().map(|r| format!("{:+.1}", r - first)).collect();
        println!("  {:<20} {}", o.label, reps.join("  "));
    }

    if !m.iter().all(|v| v.valid) {
        match approx_wander(&m, plan.reps) {
            Some(w) => println!(
                "\n⚠ Latence qui bouge pendant la mesure : synchro approximative à ±{w:.0} ms (valeur médiane retenue)."
            ),
            None => {
                return Err("mesure rejetée : rien n'a été modifié. Rapprochez les sorties signalées et recommencez.".into())
            }
        }
    }
    let current: Vec<f64> = outs.iter().map(|o| o.offset_ms).collect();
    let newo = new_offsets(&arrivals, &current, ref_idx);
    println!(
        "Référence : {}",
        ref_idx.map(|r| format!("{} (offset inchangé)", outs[r].label)).unwrap_or_else(|| "moyenne des sorties".into())
    );
    for ((o, old), new) in outs.iter().zip(&current).zip(&newo) {
        println!("  {:<20} offset {:>+6.1} → {:>+6.1} ms", o.label, old, new);
    }
    if !apply {
        println!("\n(simulation : relancez avec --apply pour enregistrer)");
        return Ok(());
    }
    let path = daemon::config_path();
    let mut cfg = daemon::load_config(&path);
    for (o, v) in outs.iter().zip(&newo) {
        if v.abs() < 0.05 {
            cfg.offsets.remove(&o.key);
        } else {
            cfg.offsets.insert(o.key.clone(), *v);
        }
    }
    daemon::save_config(&path, &cfg)?;
    println!("\nOffsets enregistrés ({}). Le démon les applique dans la seconde ; relancez la calibration pour vérifier.", path.display());
    Ok(())
}

/// Demi-amplitude de variation (ms) si la mesure est exploitable en mode approximatif :
/// toutes les répétitions trouvées, signal net, variation ≤ `APPROX_MAX_WANDER_MS`.
fn approx_wander(m: &[Measure], reps: usize) -> Option<f64> {
    let mut worst: f64 = 0.0;
    for v in m {
        if v.per_rep_ms.len() != reps || v.peak_ratio < MIN_PEAK_RATIO {
            return None;
        }
        let lo = v.per_rep_ms.iter().cloned().fold(f64::INFINITY, f64::min);
        let hi = v.per_rep_ms.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        worst = worst.max((hi - lo) / 2.0);
    }
    (worst <= APPROX_MAX_WANDER_MS).then_some(worst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approximate_mode() {
        let mk = |reps: Vec<f64>, ratio: f64| Measure {
            arrival_ms: 0.0, std_ms: 5.0, peak_ratio: ratio, per_rep_ms: reps, drift_ms_per_s: 0.7, valid: false,
        };
        // Buds : ±8,5 ms → accepté ; signal faible → refusé ; ±20 ms → refusé.
        assert_eq!(approx_wander(&[mk(vec![0.0, -7.0, 10.0], 20.0)], 3), Some(8.5));
        assert_eq!(approx_wander(&[mk(vec![0.0, -7.0, 10.0], 2.0)], 3), None);
        assert_eq!(approx_wander(&[mk(vec![0.0, 40.0, 10.0], 20.0)], 3), None);
        assert_eq!(approx_wander(&[mk(vec![0.0, 1.0], 20.0)], 3), None);
    }

    /// Simule l'enregistrement : chaque sortie arrive avec son retard propre, atténuée,
    /// plus un démarrage d'enregistrement inconnu et du bruit.
    fn simulate(plan: &Plan, delays_ms: &[f64], gains: &[f32], start_offset_ms: f64, noise: f32) -> Vec<f32> {
        let chans = render(plan);
        let extra = (0.6 * RATE as f64) as usize;
        let mut x = vec![0f32; plan.total_samples() + extra];
        for (i, ch) in chans.iter().enumerate() {
            let d = ((delays_ms[i] + start_offset_ms) * RATE as f64 / 1000.0) as usize;
            for (k, s) in ch.iter().enumerate() {
                if k + d < x.len() {
                    x[k + d] += s * gains[i];
                }
            }
        }
        // bruit pseudo-aléatoire déterministe
        let mut seed: u32 = 12345;
        for v in x.iter_mut() {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            *v += noise * ((seed >> 16) as f32 / 32768.0 - 1.0);
        }
        x
    }

    #[test]
    fn finds_relative_delays() {
        let plan = Plan::new(3, 1.5);
        // Buds +12 ms, Logi 0, haut-parleurs −7 ms ; Buds bien plus faibles (écouteur près du micro)
        let x = simulate(&plan, &[12.0, 0.0, -7.0 + 50.0 - 50.0], &[0.05, 0.6, 0.4], 437.0, 0.02);
        let m = analyze(&x, &plan, 4.0);
        assert!(m.iter().all(|v| v.valid), "{m:?}");
        let rel = |i: usize| m[i].arrival_ms - m[1].arrival_ms;
        assert!((rel(0) - 12.0).abs() < 0.1, "{}", rel(0));
        assert!((rel(2) + 7.0).abs() < 0.1, "{}", rel(2));
    }

    #[test]
    fn direct_sound_despite_strong_reflections() {
        let plan = Plan::new(2, 1.5);
        let clean = simulate(&plan, &[0.0, 25.0], &[0.3, 0.3], 300.0, 0.0);
        // pièce : réflexions à +7 ms (plus forte que le direct !) et +23 ms
        let mut x = clean.clone();
        for (d, g) in [(ms_to(7.0), 1.2f32), (ms_to(23.0), 0.8)] {
            for k in 0..clean.len() - d {
                x[k + d] += g * clean[k];
            }
        }
        let mut seed: u32 = 7;
        for v in x.iter_mut() {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            *v += 0.02 * ((seed >> 16) as f32 / 32768.0 - 1.0);
        }
        let m = analyze(&x, &plan, 4.0);
        assert!(m.iter().all(|v| v.valid), "{m:?}");
        let rel = m[1].arrival_ms - m[0].arrival_ms;
        assert!((rel - 25.0).abs() < 0.3, "{rel}");
    }

    fn ms_to(v: f64) -> usize {
        (v * RATE as f64 / 1000.0) as usize
    }

    #[test]
    fn rejects_missing_output() {
        let plan = Plan::new(2, 1.5);
        let x = simulate(&plan, &[0.0, 30.0], &[0.5, 0.0], 200.0, 0.05);
        let m = analyze(&x, &plan, 4.0);
        assert!(m[0].valid);
        assert!(!m[1].valid, "{:?}", m[1]);
    }

    #[test]
    fn drift_is_rejected() {
        assert!((slope(&[0.0, 2.7, 5.4, 8.1], 1.8) - 1.5).abs() < 1e-9);
        assert_eq!(slope(&[3.0, 3.0, 3.0], 1.8), 0.0);
        // sortie dont la latence monte de 1,5 ms/s pendant la mesure (comme les Buds au démarrage)
        let plan = Plan::new(2, 1.5);
        let period = plan.slot_s * 2.0;
        let chans = render(&plan);
        let mut x = vec![0f32; plan.total_samples() + 48_000];
        for (i, ch) in chans.iter().enumerate() {
            for r in 0..plan.reps {
                let e = plan.emission(i, r);
                let extra = if i == 0 { 1.5 * r as f64 * period } else { 0.0 };
                let d = ((300.0 + extra) * 48.0) as usize;
                for k in 0..(plan.chirp_s * RATE as f64) as usize {
                    x[e + k + d] += 0.3 * ch[e + k];
                }
            }
        }
        let m = analyze(&x, &plan, 4.0);
        assert!(!m[0].valid && (m[0].drift_ms_per_s - 1.5).abs() < 0.1, "{:?}", m[0]);
        assert!(m[1].valid, "{:?}", m[1]);
    }

    #[test]
    fn offsets_from_arrivals() {
        // la sortie 0 arrive 12 ms après la 1 : son offset augmente
        assert_eq!(new_offsets(&[112.0, 100.0], &[0.0, 0.0], Some(1)), vec![12.0, 0.0]);
        // référence = moyenne
        assert_eq!(new_offsets(&[106.0, 100.0], &[5.0, 5.0], None), vec![8.0, 2.0]);
    }

    #[test]
    fn plan_and_wav() {
        let p = Plan::new(2, 1.5);
        assert_eq!(p.emission(0, 0), 72_000);
        assert_eq!(p.emission(1, 0), 72_000 + 28_800);
        assert_eq!(p.emission(0, 1), 72_000 + 2 * 28_800);
        let w = wav_s16(&render(&p));
        let back = read_wav_mono(&w).unwrap();
        assert_eq!(back.len(), p.total_samples());
        // en-tête de données à 0 (enregistrement interrompu) : on lit quand même tout
        let mut broken = w.clone();
        broken[40..44].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(read_wav_mono(&broken).unwrap().len(), p.total_samples());
    }

    #[test]
    fn xcorr_peak_position() {
        let t = chirp(1000.0, 2000.0, 0.05, 1.0);
        let mut x = vec![0f32; 10_000];
        x[1234..1234 + t.len()].copy_from_slice(&t);
        let c = xcorr_env(&x, &t);
        assert!((argmax(&c, 0, c.len()).unwrap().0 as i64 - 1234).abs() <= 1);
    }

    #[test]
    fn calib_conf_maps_channels() {
        let c = calib_conf(&["btsync.delay.a".into(), "btsync.delay.b".into()]);
        assert!(c.contains("audio.position = [ AUX0 AUX1 ]"));
        assert!(c.contains("combine.audio.position = [ AUX1 AUX1 ]"));
        assert_eq!(c.matches('{').count(), c.matches('}').count());
    }
}
