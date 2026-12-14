//! Miroir du graphe PipeWire, tenu à jour par un seul `pw-dump --monitor`.
//!
//! Un `pw-dump` complet coûte ~70 ms de CPU (≈ 470 Kio de JSON) : le relancer chaque seconde
//! consommait à lui seul ~7 % d'un cœur. En mode moniteur, PipeWire n'envoie que les objets qui
//! changent : le premier bloc est le graphe complet, puis chaque objet modifié arrive en entier,
//! et un objet retiré arrive sous la forme `{"id": N, "info": null}`.

use serde_json::Value;
use std::collections::BTreeMap;
use std::io::BufReader;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Shared {
    objects: Mutex<BTreeMap<u64, Value>>,
    /// Le premier bloc (graphe complet) est arrivé.
    ready: AtomicBool,
    /// Le processus a fermé sa sortie (PipeWire arrêté ou redémarré).
    ended: AtomicBool,
    /// Incrémenté à chaque bloc reçu.
    generation: AtomicU64,
}

pub struct PwMonitor {
    child: Child,
    shared: Arc<Shared>,
}

/// Applique un bloc du moniteur au miroir.
fn apply(objects: &mut BTreeMap<u64, Value>, block: Value) {
    for o in block.as_array().into_iter().flatten() {
        let Some(id) = o.get("id").and_then(|v| v.as_u64()) else { continue };
        let removed = o.get("info").is_some_and(|i| i.is_null())
            || (o.get("metadata").is_some_and(|m| m.is_null()) && o.get("type").is_none());
        if removed {
            objects.remove(&id);
        } else {
            objects.insert(id, o.clone());
        }
    }
}

impl PwMonitor {
    pub fn start() -> std::io::Result<Self> {
        let mut child = Command::new("pw-dump")
            .args(["--monitor", "--no-colors"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().expect("stdout");
        let shared = Arc::new(Shared::default());
        let sh = shared.clone();
        std::thread::spawn(move || {
            let stream = serde_json::Deserializer::from_reader(BufReader::new(stdout)).into_iter::<Value>();
            for block in stream {
                let Ok(block) = block else { break };
                apply(&mut sh.objects.lock().unwrap(), block);
                sh.ready.store(true, Ordering::Release);
                sh.generation.fetch_add(1, Ordering::AcqRel);
            }
            sh.ended.store(true, Ordering::Release);
        });
        Ok(Self { child, shared })
    }

    /// Le moniteur fonctionne et a reçu le graphe complet.
    pub fn healthy(&mut self) -> bool {
        !self.shared.ended.load(Ordering::Acquire)
            && self.shared.ready.load(Ordering::Acquire)
            && matches!(self.child.try_wait(), Ok(None))
    }

    pub fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// Copie du graphe au format de `pw-dump` (tableau d'objets).
    pub fn snapshot(&self) -> Value {
        Value::Array(self.shared.objects.lock().unwrap().values().cloned().collect())
    }

    /// Attend qu'un nouveau bloc arrive (après une commande), au plus `timeout`.
    pub fn wait_change(&self, since: u64, timeout: std::time::Duration) {
        let t = std::time::Instant::now();
        while self.generation() == since && t.elapsed() < timeout {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

impl Drop for PwMonitor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn insert_replace_remove() {
        let mut m = BTreeMap::new();
        apply(&mut m, json!([{"id": 1, "type": "Node", "info": {"state": "idle"}}, {"id": 2, "type": "Port", "info": {}}]));
        assert_eq!(m.len(), 2);
        apply(&mut m, json!([{"id": 1, "type": "Node", "info": {"state": "running"}}]));
        assert_eq!(m[&1]["info"]["state"], "running");
        apply(&mut m, json!([{"id": 2, "info": null}]));
        assert!(!m.contains_key(&2));
        // métadonnée mise à jour puis retirée
        apply(&mut m, json!([{"id": 3, "type": "Metadata", "metadata": [{"key": "clock.quantum", "value": 1024}]}]));
        assert!(m.contains_key(&3));
        apply(&mut m, json!([{"id": 3, "metadata": null}]));
        assert!(!m.contains_key(&3));
    }
}
