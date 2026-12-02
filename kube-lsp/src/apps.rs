//! Cluster browsers the user installed themselves: k9s in Zed's terminal and
//! the Headlamp desktop app. Both get the cluster chosen for the session.
//! Nothing is downloaded; when a tool is missing, how to install it is shown.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::kubectl::{safe_arg, Kubectl};

pub struct Options {
    /// k9s view to open, e.g. `deployments`.
    pub view: Option<String>,
    pub file: Option<String>,
    pub line: Option<usize>,
    pub namespace: Option<String>,
    /// Passed on to k9s as they are, e.g. `--readonly`.
    pub rest: Vec<String>,
}

const K9S_INSTALL: &str = "\
k9s is not installed (or not on PATH). Install it, then run this task again:
    Windows:  winget install Derailed.k9s   (or: scoop install k9s, choco install k9s)
    macOS:    brew install derailed/k9s/k9s
    Linux:    brew install derailed/k9s/k9s, or a package from https://github.com/derailed/k9s/releases
More: https://k9scli.io/topics/install/";

const HEADLAMP_INSTALL: &str = "\
Headlamp is not installed. Install the desktop app, then run this task again:
    Windows:  winget install Headlamp.Headlamp   (or: choco install headlamp)
    macOS:    brew install --cask headlamp
    Linux:    flatpak install io.kinvolk.Headlamp, or an AppImage from https://headlamp.dev
Installed somewhere else? Set KUBE_LSP_HEADLAMP to its path in the task's \"env\".
More: https://headlamp.dev/docs/latest/installation/desktop/";

/// `kube-lsp k9s`: runs k9s on the session's cluster and namespace, on the
/// view of the resource under the cursor when given `--file`/`--line`.
pub fn k9s(kubectl: &Kubectl, opts: Options) -> Result<(), String> {
    let mut view = opts.view.clone();
    let mut namespace = opts.namespace.clone();
    if let (Some(file), Some(line)) = (&opts.file, opts.line) {
        let (kind, ns) = kind_at(file, line)?;
        view = Some(kind);
        namespace = namespace.or(ns);
    }
    let args = k9s_args(kubectl, view.as_deref(), namespace.or_else(|| kubectl.default_namespace()).as_deref(), &opts.rest)?;
    match Command::new("k9s").args(&args).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("k9s exited with {status}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(K9S_INSTALL.into()),
        Err(e) => Err(format!("could not start k9s: {e}")),
    }
}

fn k9s_args(kubectl: &Kubectl, view: Option<&str>, namespace: Option<&str>, rest: &[String]) -> Result<Vec<String>, String> {
    let (kubeconfig, context) = kubectl.target();
    let mut args = Vec::new();
    if let Some(k) = kubeconfig {
        args.extend(["--kubeconfig".into(), k]);
    }
    if let Some(c) = context {
        args.extend(["--context".into(), c]);
    }
    if let Some(ns) = namespace {
        args.extend(["--namespace".into(), safe_arg(ns, "namespace")?]);
    }
    if let Some(v) = view {
        args.extend(["--command".into(), safe_arg(v, "view")?]);
    }
    args.extend(rest.iter().cloned());
    Ok(args)
}

/// Lower-case kind and namespace of the resource at 1-based `line`.
fn kind_at(file: &str, line: usize) -> Result<(String, Option<String>), String> {
    let resources = crate::buffers::load(Path::new(file))?;
    let line = line.saturating_sub(1);
    let doc = resources
        .into_iter()
        .find(|r| (r.start..r.end).contains(&line))
        .ok_or("the cursor is not inside a resource")?;
    let kind = doc.kind.ok_or("the resource under the cursor has no kind")?;
    Ok((kind.to_lowercase(), doc.namespace))
}

/// `kube-lsp headlamp`: opens the Headlamp desktop app with the session's
/// kubeconfig. Headlamp lists every context in it as a cluster.
pub fn headlamp(kubectl: &Kubectl) -> Result<(), String> {
    let (kubeconfig, context) = kubectl.target();
    let Some(mut cmd) = headlamp_command() else { return Err(HEADLAMP_INSTALL.into()) };
    if let Some(k) = &kubeconfig {
        cmd.env("KUBECONFIG", k);
        if is_flatpak(&cmd) {
            cmd.arg(format!("--env=KUBECONFIG={k}"));
        }
    }
    if is_flatpak(&cmd) {
        cmd.arg("io.kinvolk.Headlamp");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    detach(&mut cmd);
    cmd.spawn().map_err(|e| format!("could not start Headlamp: {e}"))?;
    let context = context.unwrap_or_else(|| kubectl.current_context());
    let source = kubeconfig.map_or("your default kubeconfig".to_string(), |k| format!("the kubeconfig {k}"));
    println!("Opened Headlamp with {source}. Choose the cluster \"{context}\" there.");
    Ok(())
}

fn is_flatpak(cmd: &Command) -> bool {
    cmd.get_program() == "flatpak"
}

/// Where Headlamp is, in the order its installers put it.
fn headlamp_command() -> Option<Command> {
    if let Some(path) = std::env::var_os("KUBE_LSP_HEADLAMP").filter(|p| !p.is_empty()) {
        return Some(Command::new(path));
    }
    let env_path = |var: &str, rest: &str| std::env::var_os(var).map(|base| PathBuf::from(base).join(rest));
    let candidates: Vec<PathBuf> = if cfg!(windows) {
        [
            env_path("LOCALAPPDATA", "Programs/Headlamp/Headlamp.exe"),
            env_path("ProgramFiles", "Headlamp/Headlamp.exe"),
        ]
        .into_iter()
        .flatten()
        .collect()
    } else if cfg!(target_os = "macos") {
        [
            Some(PathBuf::from("/Applications/Headlamp.app/Contents/MacOS/Headlamp")),
            env_path("HOME", "Applications/Headlamp.app/Contents/MacOS/Headlamp"),
        ]
        .into_iter()
        .flatten()
        .collect()
    } else {
        Vec::new()
    };
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(Command::new(found));
    }
    if let Some(found) = on_path("headlamp") {
        return Some(Command::new(found));
    }
    let flatpak = Command::new("flatpak")
        .args(["info", "io.kinvolk.Headlamp"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    flatpak.then(|| {
        let mut cmd = Command::new("flatpak");
        cmd.arg("run");
        cmd
    })
}

fn on_path(name: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .flat_map(|dir| exts.iter().map(move |e| dir.join(format!("{name}{e}"))))
        .find(|p| p.is_file())
}

/// Lets the app outlive the task's terminal.
fn detach(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // no SIGHUP when the terminal closes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_k9s_arguments() {
        let kubectl = Kubectl {
            kubeconfig: Some("/tmp/kc".into()),
            context: Some("dev".into()),
            ignore_session: true,
            ..Kubectl::default()
        };
        let args = k9s_args(&kubectl, Some("deployment"), Some("web"), &["--readonly".into()]).unwrap();
        assert_eq!(
            args,
            ["--kubeconfig", "/tmp/kc", "--context", "dev", "--namespace", "web", "--command", "deployment", "--readonly"]
        );
        assert!(k9s_args(&kubectl, Some("-x"), None, &[]).is_err());
    }
}
