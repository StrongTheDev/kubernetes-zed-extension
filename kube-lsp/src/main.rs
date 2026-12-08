mod apps;
mod buffers;
mod checks;
mod cli;
mod cluster;
mod forward;
mod helm;
mod install;
mod kubectl;
mod kustomize;
mod lint;
mod lsp;
mod manifest;
mod mcp;
mod refs;
mod rollout;
mod schema;
mod secret;
mod session;
mod status;
mod terminal;
mod tree;
mod yaml;

use kubectl::Kubectl;

const USAGE: &str = "\
kube-lsp — Kubernetes tooling for Zed

USAGE:
    kube-lsp lsp [--context NAME] [--kubeconfig PATH] [--namespace NS] [--kubectl PATH]
    kube-lsp mcp [--read-only] [--context NAME] [--kubeconfig PATH] [--namespace NS] [--kubectl PATH]

  Session commands (run them as Zed tasks; they affect the editor and Agent):
    kube-lsp select-kubeconfig [PATH] [--context NAME]   no PATH opens a file picker
    kube-lsp switch-context [NAME]
    kube-lsp set-namespace [NAME | -]                     `-` = the context's default
    kube-lsp reset-session
    kube-lsp status
    kube-lsp install-tasks                                merge these commands into Zed's tasks.json

  In the terminal, until Ctrl+C (no target = pick from the cluster):
    kube-lsp logs [POD | KIND/NAME] [--namespace NS] [--container C] [--tail N]
        follows every pod of a workload, new ones included, and reconnects
    kube-lsp shell [POD | KIND/NAME] [--namespace NS] [--container C]
    kube-lsp port-forward [POD | KIND/NAME] [PORT | LOCAL:REMOTE ...] [--namespace NS]
    kube-lsp k9s [VIEW] [--namespace NS] [K9S FLAGS...]  k9s on the session's cluster
    kube-lsp headlamp                                     the Headlamp app with the session's kubeconfig

  For the resource under the cursor, add `--file PATH --line N`, or `--at-cursor`
  in a Zed task (reads $ZED_FILE/$ZED_ROW from the environment).
";

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "lsp".into());
    let mut kubectl = Kubectl::default();
    let mut read_only = false;
    let mut positional: Option<String> = None;
    let mut namespace: Option<String> = None;
    let mut term = terminal::Options::default();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--read-only" => read_only = true,
            "--context" => kubectl.context = args.next(),
            "--kubeconfig" => kubectl.kubeconfig = args.next(),
            "--kubectl" => kubectl.bin = args.next().unwrap_or(kubectl.bin),
            "--namespace" | "-n" => namespace = args.next(),
            "--file" => term.file = args.next(),
            "--line" => term.line = args.next().and_then(|l| l.parse().ok()),
            // Zed exports task variables to the task's environment. Reading
            // them there avoids the shell, which splits paths with spaces.
            "--at-cursor" => match (std::env::var("ZED_FILE"), std::env::var("ZED_ROW")) {
                (Ok(file), Ok(row)) if !file.is_empty() => {
                    term.file = Some(file);
                    term.line = row.parse().ok();
                }
                _ => {
                    eprintln!("kube-lsp: no file is open. Open a manifest, put the cursor in a resource and run the task again.");
                    std::process::exit(1);
                }
            },
            "--container" | "-c" => term.container = args.next(),
            "--tail" => term.tail = args.next().and_then(|t| t.parse().ok()),
            "--stdio" => {} // passed by some clients; stdio is the only transport
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            _ if (arg == "-" || !arg.starts_with('-')) && positional.is_none() => positional = Some(arg),
            _ if !arg.starts_with('-') && mode == "port-forward" => term.rest.push(arg),
            _ if mode == "k9s" => term.rest.push(arg),
            _ => {
                eprintln!("unknown argument: {arg}\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }

    let result = match mode.as_str() {
        "lsp" => {
            kubectl.namespace = namespace;
            lsp::run(kubectl)
        }
        "mcp" => {
            kubectl.namespace = namespace;
            mcp::run(kubectl, read_only)
        }
        // For session commands `--context` names the context to select.
        "select-kubeconfig" => {
            let choice = kubectl.context.take();
            cli::select_kubeconfig(&kubectl, positional, choice)
        }
        "switch-context" => {
            let choice = positional.or_else(|| kubectl.context.take());
            cli::switch_context(&kubectl, choice)
        }
        "set-namespace" => cli::set_namespace(&kubectl, positional.or(namespace)),
        "logs" | "shell" | "port-forward" => {
            if term.file.is_some() {
                // The target comes from the file, so a lone positional is a port.
                term.rest.splice(0..0, positional.take());
            }
            term.target = positional;
            term.namespace = namespace;
            match mode.as_str() {
                "logs" => terminal::logs(&kubectl, term),
                "shell" => terminal::shell(&kubectl, term),
                _ => terminal::port_forward(&kubectl, term),
            }
        }
        "k9s" => {
            let opts = apps::Options {
                view: positional,
                file: term.file,
                line: term.line,
                namespace,
                rest: term.rest,
            };
            apps::k9s(&kubectl, opts)
        }
        "headlamp" => apps::headlamp(&kubectl),
        "install-tasks" => install::install_tasks().map(|message| println!("{message}")),
        "reset-session" => cli::reset(&kubectl),
        "status" => cli::status(&kubectl),
        "--version" | "version" => {
            println!("kube-lsp {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("kube-lsp: {e}");
        std::process::exit(1);
    }
}
