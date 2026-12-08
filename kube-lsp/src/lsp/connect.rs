//! Choosing the cluster: connecting a kubeconfig and switching context.

use super::*;

impl Server {
    // -- cluster selection ---------------------------------------------------

    /// "Connect using this kubeconfig": works for a file on disk (relative
    /// certificate paths keep working) and for pasted, unsaved contents.
    pub(super) fn use_kubeconfig(&mut self, uri: &str, text: &str) {
        let normalize = |s: &str| s.replace("\r\n", "\n");
        let on_disk = uri_to_path(uri)
            .filter(|p| std::fs::read_to_string(p).is_ok_and(|disk| normalize(&disk) == normalize(text)));
        let path = match on_disk {
            Some(p) => p,
            None => match session::store_kubeconfig(text) {
                Ok(p) => p,
                Err(e) => return self.client.show(1, format!("Kubernetes: could not store kubeconfig: {e}")),
            },
        };
        self.prompt_context(Some(path.to_string_lossy().into_owned()));
    }

    /// Lists the contexts of `kubeconfig` (or of the active one) and lets the
    /// user pick; a lone context in a newly connected file is used directly.
    pub(super) fn prompt_context(&mut self, kubeconfig: Option<String>) {
        let kubectl = match &kubeconfig {
            Some(path) => self.kubectl.for_kubeconfig(path, None),
            None => self.kubectl.clone(),
        };
        let choices = match kubectl.contexts() {
            Ok(c) if !c.is_empty() => c,
            other => {
                if let Some(k) = &kubeconfig {
                    session::discard_unused(k);
                }
                return self.client.show(
                    1,
                    match other {
                        Err(e) => format!("Kubernetes: invalid kubeconfig: {e}"),
                        Ok(_) => "Kubernetes: this kubeconfig defines no contexts".into(),
                    },
                );
            }
        };
        if choices.len() == 1 && kubeconfig.is_some() {
            let context = choices.into_iter().next();
            return self.activate(Session { kubeconfig, context, namespace: None });
        }
        let mut actions: Vec<Value> = choices.iter().map(|c| json!({ "title": c })).collect();
        actions.push(json!({ "title": "Cancel" }));
        let id = self.client.request(
            "window/showMessageRequest",
            json!({
                "type": 3,
                "message": format!("Kubernetes: choose a context (currently {})", self.kubectl.current_context()),
                "actions": actions
            }),
        );
        self.pending.insert(id, Pending::Context { kubeconfig, choices });
    }

    pub(super) fn activate(&mut self, new: Session) {
        if let Err(e) = session::save(&new) {
            return self.client.show(1, format!("Kubernetes: could not save session: {e}"));
        }
        let (client, kubectl, label) = (self.client.clone(), self.kubectl.clone(), new.describe());
        // Verify in the background; connecting can take a while.
        std::thread::spawn(move || match kubectl.server_version() {
            Ok(v) => client.show(
                3,
                format!("Kubernetes: connected to {label} (server {v}). Editor actions and tasks now use this cluster."),
            ),
            Err(e) => client.show(2, format!("Kubernetes: switched to {label}, but the cluster is not reachable: {e}")),
        });
    }

}
