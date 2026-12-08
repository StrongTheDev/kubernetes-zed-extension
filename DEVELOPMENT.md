# Developing the Kubernetes plugin

## How it fits together

| Part | Where | What it does |
|---|---|---|
| **Zed extension** (WASM) | repo root (`extension.toml`, `src/lib.rs`) | Registers the `kube-lsp` language server for YAML. Downloads the helper from GitHub releases and launches it |
| **`kube-lsp`** (native) | [`kube-lsp/`](kube-lsp) | One binary. `kube-lsp lsp` is the language server, `kube-lsp mcp` the MCP server, and the other subcommands are what the Zed tasks run. Everything talks to the cluster through `kubectl` |

Shelling out to `kubectl` instead of linking a Kubernetes client means every auth
plugin and kubeconfig layout that works in the terminal works here too.

### Finding the binary

The extension looks for `kube-lsp` in this order:

1. `lsp.kube-lsp.binary.path` from settings
2. The latest GitHub release for the platform (macOS, Linux musl and Windows, on
   x86_64 and arm64), downloaded into the extension's work directory. Offline, the
   newest one downloaded before
3. `kube-lsp` on PATH

The path handed to Zed is relative to the work directory on purpose: Zed joins it
onto that directory, and an absolute path seen from WASM (`/C:/…`) isn't one
Windows understands.

### The launcher and the tasks

Tasks can't see the extension's versioned download directory. So whenever the
language server starts it copies itself to a fixed path, `bin/kube-lsp` in the
state directory.

The state directory (session, caches, launcher, output) is `state/` in the
extension's work directory (`…/Zed/extensions/work/kubernetes-lsp/state`) when
`kube-lsp` runs from there, either as a download (`kube-lsp-v*/`) or as the
launcher (`state/bin/`), so nothing is written outside Zed's folders and
uninstalling the extension removes it. Run from anywhere else, it is
`%LOCALAPPDATA%\kube-lsp` or `~/.local/state/kube-lsp`. `KUBE_LSP_STATE_DIR`
overrides both.
On Windows a running copy is locked, so it is renamed aside as `old-<pid>` and
deleted later.

The **Set up command palette tasks** code action writes
[`zed/tasks.json`](zed/tasks.json), with `command` pointing at the launcher, to
`zed-tasks.jsonc` in the output directory and opens it for the user to paste. It
never edits Zed's own `tasks.json`; it only reads it to tell whether the tasks
are missing or outdated. `kube-lsp install-tasks`, run by hand, merges them in
instead: the merge keeps comments, other tasks and fields the user changed, and
only adds missing tasks and repoints `command`. The template is
compiled in with `include_str!`, so new tasks ship with a new binary and the action
reappears as **Update**.

### Session

The cluster chosen in the editor or a task is stored in `kube-lsp/session.json`
in the state directory, and every kubectl call reads it, so the editor, tasks and
MCP server always agree. It is passed as `--kubeconfig/--context/--namespace`; the
user's kubeconfig is never written.

### Schemas

Completion and validation use the cluster's OpenAPI v3 (`kubectl get --raw
/openapi/v3`). Each group-version document is cached on disk under
`openapi/<cluster hash>/`, keyed by the hash the server publishes. While typing
only the cache is used; opening or saving a file may fetch.

### Live status

`textDocument/inlayHint` answers from a cache. Missing or older than 10 s entries
wake a background thread that runs one `kubectl get <kind/name>… -o json
--ignore-not-found` per namespace and sends `workspace/inlayHint/refresh` when
something changed. It polls every 15 s (4 s while something shows `⟳`) for
documents whose hints were asked for in the last two minutes.

### Kustomize and Helm

A kustomization isn't a cluster object, so its schema is compiled in
(`kustomization.json`, in the same layout as the cluster's OpenAPI so `schema.rs`
validates and completes it). The code actions run `kubectl kustomize` and then
feed the output through the same apply / diff / dry-run path as a manifest, which
keeps the session's default namespace handling. kustomize reads from disk, so the
actions refuse while an open buffer in the folders it reads has unsaved changes.

Helm templates are left to the Helm extension. Files under a chart's `templates/`
(and `Chart.yaml`) get no diagnostics, code actions or inlay hints, and the
workspace index skips them. An extension can't claim a folder for a language:
`path_suffixes` matches file names only, and `first_line_pattern` is consulted
only when no suffix matches. So the README asks users for a `file_types` mapping.

### k9s and Headlamp

Neither is bundled or downloaded. `kube-lsp k9s` runs k9s in the task's terminal
with `--kubeconfig/--context/--namespace` from the session. `kube-lsp headlamp`
starts the desktop app detached, with `KUBECONFIG` pointing at the session's
kubeconfig (Headlamp has no flag to pick a context).

## Layout

```
extension.toml        Zed manifest (language server)
src/lib.rs            WASM extension: finds or downloads kube-lsp, launches it
kube-lsp/src/
  main.rs             CLI entry: lsp | mcp | session commands | terminal commands
  lsp/                Language server
    mod.rs            Startup, message loop, shared state
    diagnostics.rs    Checks while typing, dry-run on save
    completion.rs     Hover and completion
    actions.rs        Code actions and the commands they run
    connect.rs        Connecting a kubeconfig, switching context
    navigation.rs     Definition, usages, rename, outline
    live.rs           Live status inlay hints
  rollout.rs          Rollout history for the undo confirmation
  mcp.rs              MCP server
  tree.rs             Positioned YAML tree for validation
  schema.rs           OpenAPI v3: cache, completion, validation
  refs.rs             Cross-resource references, usages, workspace index
  checks.rs           Broken reference / selector / port warnings
  lint.rs             Best-practice hints
  kustomize.rs        Kustomization schema, path checks and completion, builds
  kustomization.json  Built-in schema of kustomization files (OpenAPI layout)
  helm.rs             Recognises Helm chart files, which are left alone
  apps.rs             Opens k9s / Headlamp on the session's cluster
  status.rs           Live status summaries for inlay hints
  secret.rs           Secret data <-> stringData conversion, base64
  forward.rs          Background port-forwards started from the editor
  terminal.rs         logs / shell / port-forward tasks
  cluster.rs          Cached cluster lookups for the checks and completion
  manifest.rs         kubectl input: namespace batching, Secret redaction
  buffers.rs          Unsaved buffer outlines for tasks
  install.rs          Task launcher, tasks snippet, `install-tasks` merge
  kubectl.rs          kubectl wrapper (cluster/namespace selection, timeouts)
  session.rs          Active cluster selection shared by everything
  cli.rs              select-kubeconfig / switch-context / set-namespace / status
  yaml.rs             Position-preserving manifest analysis
zed/tasks.json        Command palette entries (Zed tasks)
zed/keymap.json       Optional key bindings
.github/workflows/    kube-lsp builds and releases, extension check, registry PR
examples/demo.yaml    Try hovers and actions here
```

## Building and running

```sh
cargo test --manifest-path kube-lsp/Cargo.toml
cargo clippy --manifest-path kube-lsp/Cargo.toml -- -D warnings
cargo clippy --target wasm32-wasip2 -- -D warnings      # the extension
```

To try a local build in Zed:

1. `zed: install dev extension` and pick the repository root.
2. Point the extension at your build, since it otherwise downloads the release:

   ```jsonc
   "lsp": { "kube-lsp": { "binary": { "path": "/path/to/target/debug/kube-lsp" } } }
   ```

3. Restart the language server (`editor: restart language server`) after each build.
   The language server logs are under `dev: open language server logs`.

The subcommands run on their own too, which is handy for the task code:

```sh
kube-lsp logs deploy/web
kube-lsp port-forward svc/web 8080:80
kube-lsp k9s deployments --readonly
kube-lsp shell --file app.yaml --line 12
kube-lsp --help
```

For tests that must not touch your own setup, point the state at a temporary
directory: `KUBE_LSP_STATE_DIR` moves the session, caches and launcher, `KUBE_LSP_ZED_TASKS` the tasks file, and `KUBECONFIG`
a throwaway cluster such as one from `k3d cluster create`.

## Releasing

[`.github/workflows/kube-lsp.yml`](.github/workflows/kube-lsp.yml) runs clippy and
the tests, then builds all six targets on every push or pull request that touches
`kube-lsp/` or `zed/tasks.json`. On `main`, if the version in
`kube-lsp/Cargo.toml` has no `kube-lsp-v<version>` release yet, it publishes that
release with the archives. **To ship a new helper, bump that version.** The
extension picks it up the next time Zed starts.

The extension itself has its own version in `extension.toml` and `Cargo.toml`;
[`release.yml`](.github/workflows/release.yml) opens the pull request to the
extension registry.

## Publishing checklist

Zed's [publishing requirements](https://zed.dev/docs/extensions)
in short, and where this extension stands:

- The language server is downloaded, not bundled. ✅
- No MCP server registration (Zed no longer accepts new MCP server extensions);
  `kube-lsp mcp` is documented for manual setup instead. ✅
- Everything stays in the extension's work directory: the downloads, and the
  language server's state in `state/`. It never edits Zed's settings or
  `tasks.json`: the tasks action opens a snippet for the user to paste. ✅
- The extension provides only a language server, so its ID ends in `-lsp`
  (`kubernetes-lsp`). ✅
- Test the extension inside Zed at the commit you submit.
