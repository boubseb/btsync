//! Choix LE Audio / Bluetooth classique.
//!
//! - `auto` (défaut) : si le PC **et** les écouteurs gèrent LE Audio, on passe les écouteurs en
//!   LE Audio (profil `bap-*`) : leur latence est alors connue (Presentation Delay), sans micro.
//!   Sinon on reste en Bluetooth classique (estimation PipeWire + calibration).
//! - `force` : LE Audio uniquement ; les appareils Bluetooth sans LE Audio sortent du groupe.
//!   Refusé si le PC ne gère pas LE Audio (contrôleur < 5.2) : on sait que c'est impossible.
//! - `off` : toujours en Bluetooth classique (A2DP).

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LeMode {
    #[default]
    Auto,
    Force,
    Off,
}

impl LeMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "force" | "forcé" | "on" => Some(Self::Force),
            "off" | "classique" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Force => "force",
            Self::Off => "off",
        }
    }

    /// Mode réellement appliqué : « forcé » sans LE Audio côté PC n'a pas de sens.
    pub fn effective(self, pc_le: bool) -> Self {
        if self == Self::Force && !pc_le { Self::Auto } else { self }
    }
}

/// Profil d'une carte Bluetooth PipeWire.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub index: u64,
    pub name: String,
    pub available: bool,
}

fn is_le(name: &str) -> bool {
    name.starts_with("bap")
}

fn is_a2dp(name: &str) -> bool {
    name.starts_with("a2dp")
}

/// Profil à activer sur la carte, ou `None` s'il ne faut rien changer.
pub fn wanted_profile(mode: LeMode, pc_le: bool, profiles: &[Profile], active: &str) -> Option<u64> {
    let pick = |pred: fn(&str) -> bool, preferred: &str| {
        let avail: Vec<&Profile> = profiles.iter().filter(|p| p.available && pred(&p.name)).collect();
        avail.iter().find(|p| p.name == preferred).or(avail.first()).map(|p| p.index)
    };
    match mode.effective(pc_le) {
        LeMode::Off if is_le(active) => pick(is_a2dp, "a2dp-sink"),
        LeMode::Auto | LeMode::Force if pc_le && !is_le(active) && is_a2dp(active) || active == "off" && pc_le => {
            pick(is_le, "bap-sink")
        }
        _ => None,
    }
}

/// En mode forcé, un appareil Bluetooth qui ne joue pas en LE Audio sort du groupe.
pub fn allowed_in_group(mode: LeMode, pc_le: bool, wired: bool, profile: Option<&str>) -> bool {
    wired || mode.effective(pc_le) != LeMode::Force || profile.is_some_and(is_le)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profs(names: &[&str]) -> Vec<Profile> {
        names.iter().enumerate().map(|(i, n)| Profile { index: i as u64, name: n.to_string(), available: true }).collect()
    }

    #[test]
    fn auto_switches_to_le_only_when_both_support_it() {
        let both = profs(&["off", "a2dp-sink", "bap-sink", "headset-head-unit"]);
        assert_eq!(wanted_profile(LeMode::Auto, true, &both, "a2dp-sink"), Some(2));
        assert_eq!(wanted_profile(LeMode::Auto, false, &both, "a2dp-sink"), None, "PC 4.2 : on reste en classique");
        let classic = profs(&["off", "a2dp-sink", "headset-head-unit"]);
        assert_eq!(wanted_profile(LeMode::Auto, true, &classic, "a2dp-sink"), None, "écouteurs sans LE Audio");
        assert_eq!(wanted_profile(LeMode::Auto, true, &both, "bap-sink"), None, "déjà en LE Audio");
        assert_eq!(wanted_profile(LeMode::Auto, true, &both, "headset-head-unit"), None, "appel en cours : on ne touche pas");
    }

    #[test]
    fn off_returns_to_a2dp_and_force_needs_a_capable_pc() {
        let both = profs(&["off", "a2dp-sink-sbc", "a2dp-sink", "bap-sink"]);
        assert_eq!(wanted_profile(LeMode::Off, true, &both, "bap-sink"), Some(2));
        assert_eq!(wanted_profile(LeMode::Off, true, &both, "a2dp-sink"), None);
        assert_eq!(LeMode::Force.effective(false), LeMode::Auto);
        assert!(!allowed_in_group(LeMode::Force, true, false, Some("a2dp-sink")));
        assert!(allowed_in_group(LeMode::Force, true, false, Some("bap-sink")));
        assert!(allowed_in_group(LeMode::Force, true, true, None), "filaire toujours permis");
        assert!(allowed_in_group(LeMode::Force, false, false, Some("a2dp-sink")), "forcé impossible sur PC 4.2");
        assert_eq!(LeMode::parse("forcé"), Some(LeMode::Force));
    }
}
