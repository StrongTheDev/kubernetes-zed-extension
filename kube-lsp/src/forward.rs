//! Port-forwards started from the editor. They run in the background until
//! stopped from a code action or until the language server exits.

use std::io::{BufRead, BufReader, Read};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crate::kubectl::Kubectl;

/// How long kubectl may take to report that it listens.
const START_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub id: u64,
    /// `Service/web`
    pub label: String,
    pub namespace: Option<String>,
    pub context: String,
    /// `(local, remote)`
    pub ports: Vec<(u16, u16)>,
}

impl Info {
    pub fn describe(&self) -> String {
        self.ports.iter().map(|(l, r)| format!("localhost:{l} → {r}")).collect::<Vec<_>>().join(", ")
    }
}

struct Running {
    info: Info,
    child: Child,
}

#[derive(Default)]
pub struct Forwards {
    next: AtomicU64,
    running: Arc<Mutex<Vec<Running>>>,
}

/// A free local port for `remote`: the same number if possible, so URLs
/// look familiar, then `remote + 8000` (80 → 8080), then any.
pub fn local_port(remote: u16, taken: &[u16]) -> Option<u16> {
    let try_bind = |p: u16| {
        std::net::TcpListener::bind(("127.0.0.1", p)).ok()?.local_addr().ok().map(|a| a.port())
    };
    [Some(remote), remote.checked_add(8000), Some(0)]
        .into_iter()
        .flatten()
        .filter(|p| !taken.contains(p))
        .find_map(try_bind)
}

impl Forwards {
    pub fn active(&self) -> Vec<Info> {
        self.running.lock().unwrap().iter().map(|r| r.info.clone()).collect()
    }

    /// Starts `kubectl port-forward target local:remote…`. `ended` is called
    /// with kubectl's last error output if the forward stops by itself.
    pub fn start(
        &self,
        kubectl: &Kubectl,
        target: &str,
        label: &str,
        namespace: Option<&str>,
        remote: &[u16],
        ended: impl FnOnce(Info, String) + Send + 'static,
    ) -> Result<Info, String> {
        let taken: Vec<u16> = self.active().iter().flat_map(|i| i.ports.iter().map(|p| p.0)).collect();
        let mut ports = Vec::new();
        for &r in remote {
            let mut busy = taken.clone();
            busy.extend(ports.iter().map(|(l, _)| *l));
            ports.push((local_port(r, &busy).ok_or("no free local port")?, r));
        }
        let mut args: Vec<String> = vec!["port-forward".into(), target.into()];
        args.extend(ports.iter().map(|(l, r)| format!("{l}:{r}")));
        if let Some(ns) = namespace {
            args.extend(["--namespace".into(), ns.into()]);
        }
        let mut child = kubectl
            .spawn(&args.iter().map(String::as_str).collect::<Vec<_>>())
            .map_err(|e| format!("failed to run kubectl: {e}"))?;
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());

        let errors = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = stderr {
            let errors = errors.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut e = errors.lock().unwrap();
                    e.push_str(&String::from_utf8_lossy(&buf[..n]));
                    let len = e.len();
                    if len > 8192 {
                        e.drain(..len - 4096); // keep the latest
                    }
                }
            });
        }
        let (ready_tx, ready_rx) = mpsc::channel();
        // Sent once the forward is in the list, so the end is never missed.
        let (listed_tx, listed_rx) = mpsc::channel::<()>();
        let stdout = stdout.ok_or("kubectl has no output")?;
        let info = Info {
            id: self.next.fetch_add(1, Ordering::SeqCst) + 1,
            label: label.into(),
            namespace: namespace.map(String::from),
            context: kubectl.current_context(),
            ports,
        };
        let (running, id) = (self.running.clone(), info.id);
        let errors_at_end = errors.clone();
        std::thread::spawn(move || {
            let mut ready = Some(ready_tx);
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("Forwarding from") {
                    if let Some(tx) = ready.take() {
                        let _ = tx.send(());
                    }
                }
            }
            drop(ready); // wakes a start that is still waiting
            if listed_rx.recv().is_err() {
                return; // it never started
            }
            std::thread::sleep(Duration::from_millis(100)); // let stderr finish
            let gone = {
                let mut list = running.lock().unwrap();
                list.iter().position(|r| r.info.id == id).map(|i| list.remove(i))
            };
            // Not in the list: stopped on purpose.
            if let Some(mut r) = gone {
                let _ = r.child.wait();
                let err = errors_at_end.lock().unwrap().trim().to_string();
                ended(r.info, err);
            }
        });
        let started = ready_rx.recv_timeout(START_TIMEOUT).is_ok();
        let alive = matches!(child.try_wait(), Ok(None));
        if !started || !alive {
            let _ = child.kill();
            let _ = child.wait();
            std::thread::sleep(Duration::from_millis(100));
            let err = errors.lock().unwrap().trim().to_string();
            return Err(if err.is_empty() { "kubectl port-forward did not start".into() } else { last_lines(&err) });
        }
        self.running.lock().unwrap().push(Running { info: info.clone(), child });
        let _ = listed_tx.send(());
        Ok(info)
    }

    pub fn stop(&self, id: u64) -> Option<Info> {
        let mut list = self.running.lock().unwrap();
        let i = list.iter().position(|r| r.info.id == id)?;
        let mut r = list.remove(i);
        let _ = r.child.kill();
        let _ = r.child.wait();
        Some(r.info)
    }

    pub fn stop_all(&self) {
        for mut r in self.running.lock().unwrap().drain(..) {
            let _ = r.child.kill();
            let _ = r.child.wait();
        }
    }
}

fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_free_local_ports() {
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let busy = held.local_addr().unwrap().port();
        let got = local_port(busy, &[]).unwrap();
        assert_ne!(got, busy);
        let free = local_port(0, &[]).unwrap();
        assert_ne!(free, 0);
        assert_ne!(local_port(free, &[free]).unwrap(), free);
    }
}
