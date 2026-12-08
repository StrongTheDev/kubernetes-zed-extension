# Kubernetes plugin for Zed
```md This is an intentional markdown block
Features: 
- Field and value completion and validation from your cluster's schemas
- kubectl explain on hover
- apply/diff/delete/describe/logs/scale/restart/rollback/port-forward code actions
- live status of each object next to its name
- best-practice hints
- go to definition
- find usages
- rename
- broken reference warnings
- Kustomize: completion and checks in kustomization files, build preview, diff and apply
- log streaming, pod shells and port-forwarding in the terminal
- open k9s or Headlamp on the cluster you picked
- per-session cluster selection
- and an MCP server so the Agent can browse your cluster.
```

---

Unofficial Kubernetes tooling for [Zed](https://zed.dev), aiming at feature parity
with the JetBrains Kubernetes plugin. Open any YAML file with Kubernetes objects
and it works against the cluster your `kubectl` talks to.

## Getting started

1. **Install the extension** from Zed's extension list (`zed: extensions`).
   It downloads its helper, `kube-lsp`, from this repository's
   [releases](https://github.com/StrongTheDev/kubernetes-zed-extension/releases)
   the first time you open a YAML file.
2. **Have `kubectl` working** in your shell. The plugin uses your kubeconfig, auth
   plugins and cloud logins exactly as your terminal does.
3. **Add the command palette tasks.** Open a manifest, press `ctrl-.` (`cmd-.` on
   macOS) and choose **🧩 Set up command palette tasks**. It opens the
   "Kubernetes: …" entries (pick a kubeconfig, stream logs, open a shell,
   port-forward); paste them into your tasks file (`zed: open tasks`) and they
   show up in `task: spawn`. When an update brings new tasks the same action
   comes back as **Update command palette tasks**.
4. **Recommended settings** (`zed: open settings`):

   ```jsonc
   {
     // Live status next to each object (✓ 3/3 ready). Zed hides inlay hints by default.
     "inlay_hints": { "enabled": true },
     // F2 rename goes to the first YAML server that can rename; make it this one.
     "languages": { "YAML": { "language_servers": ["kube-lsp", "..."] } }
   }
   ```

For snippets, also install the community
[kubernetes-snippets](https://github.com/zed-kubernetes/kubernetes-snippets)
extension. The two work side by side.

## In the editor

- **Completion** of field names (with types and docs, required fields first),
  enum values and booleans from your cluster's OpenAPI schemas, CRDs included.
  Names are completed too: ConfigMaps, Secrets, Services, ServiceAccounts, PVCs,
  storage/ingress/priority classes and so on, from your workspace and the cluster,
  plus the keys of a ConfigMap or Secret and namespaces.
- **Validation while you type**: unknown fields (with a "did you mean"), wrong
  types, values outside an enum, missing required fields. A server-side dry run
  runs when you save.
- **Broken references**: a ConfigMap, Secret, PVC, Service, … that exists neither
  in the workspace nor in the cluster, a missing key, a Service selector that
  matches nothing, a `targetPort` that no container declares.
- **Best-practice hints** (shown as hints, never errors): images without a pinned
  tag, containers without resource requests or a memory limit, no readiness
  probe, privileged containers, host namespaces, `hostPath` volumes, root users,
  powerful capabilities, passwords written in plain text, and API versions that
  newer Kubernetes removed (with a one-click fix). Silence one with
  `# kube-lsp: ignore <rule>` on the line or the line above.
- **Hover** a field to read `kubectl explain` for it.
- **Go to definition** (`F12`) from a reference to the object it names, anywhere in
  the workspace, or to the live object from the cluster. On a label selector it
  lists the workloads it selects.
- **Find usages** (`shift-alt-F12`) and **rename** (`F2`) across the workspace.
  Renaming changes your files only; delete the old object from the cluster yourself.
- **Outline** of every object in the file.

### Kustomize

In a `kustomization.yaml` (or a `kind: Component`):

- **Completion** of its fields with their documentation, and of file and folder
  names under `resources`, `components`, `patches`, generator `files` and the like.
- **Checks**: unknown fields, paths that don't exist (with a "did you mean"), a
  folder without a kustomization where one is needed, and deprecated fields such
  as `bases`, `commonLabels` and `patchesStrategicMerge`.
- **Go to definition** (`F12`) on a path opens that file, or the folder's
  kustomization.
- **Code actions**: 🧱 Preview build (opens the output in a new tab), 🚀 Apply,
  🔍 Diff with cluster, 🧪 Dry-run on server and 🗑️ Delete from cluster. They use
  `kubectl kustomize`, so nothing else needs installing, and they read the files
  from disk: save your changes first.

### Helm charts

Install the [Helm](https://github.com/cabrinha/helm.zed) extension for chart
templates. Zed opens files in a chart's `templates/` folder as YAML until you map
them to Helm, so add this to your settings:

```jsonc
"file_types": { "Helm": ["**/templates/**/*.yaml", "**/templates/**/*.yml", "**/templates/**/*.tpl"] }
```

Without that mapping this plugin still leaves chart templates alone: it doesn't
report Go template syntax as errors or offer cluster actions there.

### Code actions (`ctrl-.`)

On the object under the cursor:

| | |
|---|---|
| 🚀 Apply · 🔍 Diff with cluster · 🧪 Dry-run on server | also for all objects in the file |
| 📋 Describe (events included) · 📄 Open live YAML · 📜 Show logs | opens the result in a new tab |
| ⚖️ Scale… · 🔄 Restart · ⏪ Undo last rollout | Deployments, StatefulSets (and DaemonSets, ReplicaSets where it applies). Undo shows the revision it goes back to, with its images |
| 🔌 Port-forward… · ⏹️ Stop port-forward | runs in the background until you stop it or close Zed |
| 🔓 Decode Secret data · 🔒 Encode stringData | edits the buffer so you can read and change values |
| 🗑️ Delete from cluster | asks first |

Actions that change the cluster tell you which context they ran against. Restart,
undo and delete ask for confirmation.

### Live status

With inlay hints on, each object shows its state in the cluster next to its name,
such as `✓ 3/3 ready · 2d`, `✗ CrashLoopBackOff · 4 restarts`, `⟳ Pending`,
`· ClusterIP 10.43.0.10` or `○ not in cluster`. It refreshes on its own while you
look at the file, quickly while something is still rolling out.

## In the terminal (Zed tasks)

Run them with `task: spawn` once the tasks are installed (step 3 above):

| Task | Does |
|---|---|
| Kubernetes: Stream logs (resource under cursor) | Follows the logs of every pod of the workload under the cursor. Pods created later (a rollout, a scale-up) are picked up, and streams reconnect after a container restarts |
| Kubernetes: Shell into pod (resource under cursor) | Opens `bash` (or `sh`) in a pod of the resource, asking which pod and container when there are several |
| Kubernetes: Port-forward (resource under cursor) | Forwards the resource's ports to `localhost`, reconnecting when the pod behind it is replaced |
| Kubernetes: Stream logs… · Shell into pod… · Port-forward… | The same, picking the target from the cluster |
| Kubernetes: Open k9s | Opens [k9s](https://k9scli.io) on the cluster and namespace you picked. The "resource under cursor" variant opens the view for its kind |
| Kubernetes: Open Headlamp | Opens the [Headlamp](https://headlamp.dev) desktop app with the kubeconfig you picked |
| Kubernetes: Select kubeconfig… | Opens a file dialog, then asks for the context |
| Kubernetes: Switch context… · Set default namespace… | Menus in the terminal |
| Kubernetes: Use default kubeconfig · Connection status | |

"Under the cursor" means what you see, even with unsaved edits.
[`zed/keymap.json`](zed/keymap.json) has optional key bindings, for example
`ctrl-alt-l` for logs and `ctrl-alt-s` for a shell.

k9s and Headlamp are not included: install them yourself (`winget install
Derailed.k9s`, `brew install derailed/k9s/k9s`; `winget install Headlamp.Headlamp`,
`brew install --cask headlamp`, `flatpak install io.kinvolk.Headlamp`). If one is
missing, the task tells you how to install it. Headlamp installed somewhere
unusual? Set `KUBE_LSP_HEADLAMP` to its path in the task's `env`.

## Choosing a cluster

By default the plugin uses your default kubeconfig and its current context. To use
another cluster for a while:

| You want to… | Do this |
|---|---|
| Use a kubeconfig file | Open it in Zed, press `ctrl-.`, then **🔗 Connect using this kubeconfig**, or run the **Select kubeconfig…** task |
| Paste a kubeconfig | Paste it into a new buffer, set the language to YAML, then use the same action |
| Switch context | `ctrl-.` in any manifest, then **☸️ Switch cluster context…** |
| Set a default namespace | Run the **Set default namespace…** task |
| Go back to your default | Run the **Use default kubeconfig** task |

- **Your own kubeconfig is never changed.** The choice is passed to each kubectl
  call, so your terminal keeps its own context.
- The choice lasts until you run **Use default kubeconfig**, also across Zed restarts. Editor actions,
  tasks and the Agent tools all use it.
- A kubeconfig named `config` without an extension isn't detected as YAML. Add
  `"file_types": { "YAML": ["**/.kube/config"] }` to your settings.

## Agent tools (MCP)

`kube-lsp` also has an MCP server that lets Zed's Agent list, describe, explain
and read logs of anything in the cluster, and (unless read-only) apply, delete,
scale and restart. Zed no longer accepts MCP servers in extensions, so add it
yourself in your settings:

```jsonc
"context_servers": {
  "kubernetes": {
    // Windows: "C:/Users/<you>/AppData/Local/Zed/extensions/work/kubernetes-lsp/state/bin/kube-lsp.exe"
    // macOS:   "/Users/<you>/Library/Application Support/Zed/extensions/work/kubernetes-lsp/state/bin/kube-lsp"
    "command": "/home/<you>/.local/share/zed/extensions/work/kubernetes-lsp/state/bin/kube-lsp",
    "args": ["mcp"]   // add "--read-only" to hide the tools that change the cluster
  }
}
```

That path is a copy of the helper the plugin keeps up to date. It appears after
you have opened a YAML file once.

## Settings

All optional, under `lsp.kube-lsp.initialization_options` in your Zed settings
(or a project's `.zed/settings.json`):

| Setting | Default | |
|---|---|---|
| `liveStatus` | `true` | Live status inlay hints |
| `schemaValidation` | `true` | Checks against the cluster's schemas while typing |
| `checkReferences` | `true` | Broken reference warnings |
| `bestPractices` | `true` | Best-practice hints |
| `ignoreChecks` | `[]` | Rules to turn off, e.g. `["resources", "readiness-probe"]`. All: `deprecated-api`, `image-tag`, `resources`, `readiness-probe`, `privileged`, `host-namespaces`, `run-as-root`, `capabilities`, `host-path`, `plaintext-secret`, `kustomize-deprecated` |
| `validateOnSave` | `true` | Server-side dry run on save |
| `kubeconfig` / `context` / `namespace` | | A fixed cluster for this project |
| `kubectl` | `kubectl` | Path to kubectl |

```jsonc
"lsp": {
  "kube-lsp": {
    "initialization_options": { "ignoreChecks": ["readiness-probe"], "liveStatus": false }
  }
}
```

## Privacy

- Schemas are fetched from your cluster and cached on disk, so completion and
  validation also work offline for a cluster you have used before.
- Results of actions (describe, logs, live YAML) are written to a private folder
  (`state/output` in the extension's folder inside Zed's data directory) and
  deleted after a day. Going to the definition of a Secret that is only in the
  cluster opens it with its values redacted.
- A pasted kubeconfig is copied to a private file only while you use it.
- Nothing is sent anywhere except to your cluster, and to GitHub to download the
  helper.

## Compared with the JetBrains plugin

| JetBrains feature | Here |
|---|---|
| Completion and validation, CRDs included | ✅ |
| Quick documentation | ✅ hover |
| Apply, delete, diff, dry-run | ✅ code actions |
| Describe, live YAML, events, logs | ✅ code actions, tasks |
| Scale, restart, rollback | ✅ code actions |
| Inspections (references, selectors, ports, best practices) | ✅ |
| Navigation, find usages, rename | ✅ |
| Select or paste a kubeconfig, switch context, namespace | ✅ |
| Live status of objects | ✅ inlay hints |
| Log streaming, pod shell, port-forward | ✅ in Zed's terminal; port-forwards also in the background |
| Structure view | ✅ outline |
| Live templates | ➡️ [kubernetes-snippets](https://github.com/zed-kubernetes/kubernetes-snippets) |
| Kustomize support | ✅ |
| Helm support | ➡️ [Helm](https://github.com/cabrinha/helm.zed) extension |
| Cluster browser (Services tool window) | ➡️ k9s or Headlamp, opened on your cluster by a task. Zed has no API for panels yet |

## Troubleshooting

- **Nothing happens in a YAML file**: check `kubectl get pods` works in your
  shell, then look at the "Kubernetes" entry in `dev: open language server logs`.
- **No live status**: turn on `inlay_hints` (step 4 above).
- **Tasks are missing**: run the **Set up command palette tasks** action again and paste its entries.
- **No checks in a Helm template**: on purpose, see [Helm charts](#helm-charts).

Want to build it yourself or contribute? See [DEVELOPMENT.md](DEVELOPMENT.md).

Licensed under the [MIT license](LICENSE.txt).
