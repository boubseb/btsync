//! Moteur de synchronisation : calculs purs, sans I/O.
//!
//! Pour chaque sortie i :  L_i = L_pw,i + offset_i   et   D_i = max_j(L_j) − L_i
//!   - L_pw,i : latence que PipeWire annonce pour le sink Bluetooth (paramètre `Latency`) ;
//!   - offset_i : correction par modèle + codec (manuelle aujourd'hui, calibration en J3) ;
//!   - D_i : délai que btsync insère ; la sortie la plus lente reçoit 0.

use std::collections::HashMap;

/// On ignore les variations plus petites, pour ne pas « pomper ».
pub const HYSTERESIS_MS: f64 = 3.0;
/// Au-delà, on masque le saut de délai par un fondu.
pub const FADE_ABOVE_MS: f64 = 30.0;

/// Latence (ms) d'un paramètre `Latency` PipeWire en entrée (direction « Input ») :
/// quantum × taille + rate / fréquence + ns. On garde le minimum annoncé.
pub fn pw_latency_ms(latency_params: &serde_json::Value, quantum: f64, rate: f64) -> Option<f64> {
    latency_params
        .as_array()?
        .iter()
        .filter(|l| l.get("direction").and_then(|d| d.as_str()) == Some("Input"))
        .filter_map(|l| {
            let q = l.get("minQuantum")?.as_f64()?;
            let r = l.get("minRate")?.as_f64()?;
            let ns = l.get("minNs")?.as_f64()?;
            Some(q * quantum / rate * 1000.0 + r / rate * 1000.0 + ns / 1e6)
        })
        .reduce(f64::min)
}

/// Délais à insérer : la sortie la plus lente reçoit 0, les autres attendent la différence.
pub fn target_delays(latencies: &[(String, f64)]) -> HashMap<String, f64> {
    let max = latencies.iter().map(|(_, l)| *l).fold(f64::NEG_INFINITY, f64::max);
    latencies
        .iter()
        .map(|(k, l)| (k.clone(), ((max - l) * 10.0).round() / 10.0))
        .collect()
}

/// Faut-il réappliquer ? (jamais appliqué, ou écart au-delà de l'hystérésis)
pub fn needs_update(current: Option<f64>, want: f64) -> bool {
    match current {
        None => true,
        Some(c) => (c - want).abs() >= HYSTERESIS_MS,
    }
}

/// Un Delay Report est jugé plausible s'il tombe entre 40 et 500 ms et, si un profil existe,
/// à moins de 30 % de celui-ci.
pub fn plausible_delay_report(report_ms: f64, profile_ms: Option<f64>) -> bool {
    (40.0..=500.0).contains(&report_ms)
        && profile_ms.is_none_or(|p| p > 0.0 && ((report_ms - p) / p).abs() <= 0.30)
}

/// Clé de profil : modèle (Device ID, sinon nom) + codec. Jamais d'adresse MAC.
/// Latence effective d'une sortie (ms).
/// LE Audio : les écouteurs s'engagent à jouer après le « Presentation Delay » ; PipeWire
/// l'intègre normalement à sa latence, mais on ne descend jamais en dessous.
pub fn effective_latency(pw_ms: f64, le_presentation_ms: Option<f64>) -> f64 {
    le_presentation_ms.map_or(pw_ms, |pd| pw_ms.max(pd))
}

/// D'où vient la latence utilisée : de la plus sûre à la moins sûre.
pub fn latency_source(wired: bool, le_presentation_ms: Option<f64>, delay_report_ms: Option<f64>, offset_ms: f64) -> &'static str {
    if wired {
        "filaire"
    } else if le_presentation_ms.is_some() {
        "le-audio"
    } else if delay_report_ms.is_some() {
        "delay-report"
    } else if offset_ms != 0.0 {
        "calibrée"
    } else {
        "estimée"
    }
}

/// Sources fiables sans mesure : la calibration au micro ne leur apporte rien.
pub fn source_is_known(source: &str) -> bool {
    matches!(source, "filaire" | "le-audio" | "delay-report")
}

pub fn profile_key(modalias: Option<&str>, name: &str, codec: Option<&str>) -> String {
    let model = match modalias {
        Some(m) if !m.contains("v0000p0000") => m.to_string(),
        _ => format!("nom:{}", name.trim().to_lowercase()),
    };
    format!("{model}|{}", codec.unwrap_or("?").to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_audio_latency() {
        assert_eq!(effective_latency(120.0, Some(40.0)), 120.0); // déjà compté par PipeWire
        assert_eq!(effective_latency(25.0, Some(40.0)), 40.0); // jamais sous le délai promis
        assert_eq!(effective_latency(189.0, None), 189.0);
        assert_eq!(latency_source(false, Some(40.0), None, 0.0), "le-audio");
        assert_eq!(latency_source(false, None, None, 69.5), "calibrée");
        assert_eq!(latency_source(false, None, None, 0.0), "estimée");
        assert!(source_is_known("le-audio") && !source_is_known("calibrée"));
    }

    fn lat(v: &[(&str, f64)]) -> Vec<(String, f64)> {
        v.iter().map(|(k, l)| (k.to_string(), *l)).collect()
    }

    #[test]
    fn delays_this_pc() {
        // Valeurs relevées sur ce PC : Buds 189 ms, Logi 145,2 ms
        let d = target_delays(&lat(&[("buds", 189.0), ("logi", 145.2)]));
        assert_eq!(d["buds"], 0.0);
        assert_eq!(d["logi"], 43.8);
    }

    #[test]
    fn delays_invariants() {
        // Propriétés : tous ≥ 0, le plus lent à 0, L_i + D_i constant.
        let cases = [
            vec![("a", 100.0)],
            vec![("a", 150.0), ("b", 150.0)],
            vec![("a", 80.0), ("b", 310.5), ("c", 199.9), ("d", 42.0)],
        ];
        for c in cases {
            let l = lat(&c);
            let d = target_delays(&l);
            let max = l.iter().map(|x| x.1).fold(f64::MIN, f64::max);
            assert!(d.values().all(|&x| x >= 0.0));
            assert!(d.values().any(|&x| x == 0.0));
            for (k, li) in &l {
                assert!((li + d[k] - max).abs() <= 0.05, "{k}");
            }
        }
        assert!(target_delays(&[]).is_empty());
    }

    #[test]
    fn hysteresis() {
        assert!(needs_update(None, 0.0));
        assert!(!needs_update(Some(44.0), 45.5));
        assert!(needs_update(Some(44.0), 47.0));
    }

    #[test]
    fn delay_report_plausibility() {
        assert!(plausible_delay_report(150.0, None));
        assert!(!plausible_delay_report(0.0, None));
        assert!(!plausible_delay_report(6553.5, None));
        assert!(plausible_delay_report(150.0, Some(130.0)));
        assert!(!plausible_delay_report(250.0, Some(130.0)));
    }

    #[test]
    fn latency_param() {
        let p = serde_json::json!([
            {"direction": "Input", "minQuantum": 0.0, "minRate": 0, "minNs": 189_000_000},
            {"direction": "Output", "minQuantum": 1.0, "minRate": 0, "minNs": 0}
        ]);
        assert_eq!(pw_latency_ms(&p, 1024.0, 48000.0), Some(189.0));
        let q = serde_json::json!([{"direction": "Input", "minQuantum": 1.0, "minRate": 480, "minNs": 0}]);
        let ms = pw_latency_ms(&q, 1024.0, 48000.0).unwrap();
        assert!((ms - (1024.0 / 48.0 + 10.0)).abs() < 1e-9);
    }

    #[test]
    fn keys() {
        assert_eq!(profile_key(Some("bluetooth:v0075pA013d0001"), "Galaxy Buds2 Pro", Some("AAC")), "bluetooth:v0075pA013d0001|aac");
        assert_eq!(profile_key(Some("bluetooth:v0000p0000d0000"), " Logi Z207", Some("sbc")), "nom:logi z207|sbc");
        assert_eq!(profile_key(None, "X", None), "nom:x|?");
    }
}
