//! Kustomize: the kustomization file's own fields, the files it points at,
//! and building it with `kubectl kustomize`.
//!
//! A kustomization isn't an object the cluster knows, so its schema ships
//! with the binary (`kustomization.json`) instead of coming from OpenAPI.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::kubectl::Kubectl;
use crate::schema::{self, Document, Problem, Spot};
use crate::tree::{Node, Pos};
use crate::yaml::Doc;

/// Kind name of the built-in schema, used for Components too.
pub const KIND: &str = "Kustomization";
pub const FILE_NAMES: &[&str] = &["kustomization.yaml", "kustomization.yml", "Kustomization"];
/// Best-practice rule for deprecated kustomization fields.
pub const DEPRECATED_RULE: &str = "kustomize-deprecated";

pub fn schema() -> Option<&'static Document> {
    static DOC: OnceLock<Option<Document>> = OnceLock::new();
    DOC.get_or_init(|| Document::parse(include_str!("kustomization.json"), "kustomize.config.k8s.io/v1beta1"))
        .as_ref()
}

/// Whether `doc` (in the file at `path`) is a kustomization or a component.
pub fn is_kustomization(path: &str, doc: &Doc) -> bool {
    let api_ok = doc.api_version.as_deref().is_none_or(|v| v.starts_with("kustomize.config.k8s.io"));
    matches!(doc.kind.as_deref(), Some("Kustomization" | "Component")) && api_ok
        || (doc.kind.is_none() && is_kustomization_file(path))
}

pub fn is_kustomization_file(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    FILE_NAMES.contains(&name)
}

/// The kustomization file in `dir`, if there is one.
pub fn file_in(dir: &Path) -> Option<PathBuf> {
    FILE_NAMES.iter().map(|f| dir.join(f)).find(|p| p.is_file())
}

/// What a path in a kustomization has to point at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Expect {
    /// A manifest file, or a folder with its own kustomization.
    Resource,
    /// A folder with a kustomization (`components`, `bases`).
    Dir,
    /// A YAML or JSON file (patches, CRDs, configurations).
    Yaml,
    /// Any file (generator inputs, values files).
    AnyFile,
}

/// A local or remote path written in a kustomization.
#[derive(Debug, Clone)]
pub struct PathRef {
    pub pos: Pos,
    pub path: String,
    pub expect: Expect,
}

/// Lists of plain paths, by top-level field.
const PATH_LISTS: &[(&str, Expect)] = &[
    ("resources", Expect::Resource),
    ("bases", Expect::Dir),
    ("components", Expect::Dir),
    ("crds", Expect::Yaml),
    ("patchesStrategicMerge", Expect::Yaml),
    ("generators", Expect::Resource),
    ("transformers", Expect::Resource),
    ("validators", Expect::Resource),
    ("configurations", Expect::Yaml),
];

/// `(list field, path field)`: a path inside each item of a list.
const ITEM_PATHS: &[(&str, &str, Expect)] = &[
    ("patches", "path", Expect::Yaml),
    ("patchesJson6902", "path", Expect::Yaml),
    ("replacements", "path", Expect::Yaml),
    ("configMapGenerator", "env", Expect::AnyFile),
    ("secretGenerator", "env", Expect::AnyFile),
    ("helmCharts", "valuesFile", Expect::AnyFile),
];

/// `(list field, list of paths)` inside each item of a list.
const ITEM_PATH_LISTS: &[(&str, &str, Expect)] = &[
    ("configMapGenerator", "files", Expect::AnyFile),
    ("configMapGenerator", "envs", Expect::AnyFile),
    ("secretGenerator", "files", Expect::AnyFile),
    ("secretGenerator", "envs", Expect::AnyFile),
    ("helmCharts", "additionalValuesFiles", Expect::AnyFile),
];

/// Every path the kustomization mentions.
pub fn path_refs(root: &Node) -> Vec<PathRef> {
    let mut out = Vec::new();
    let mut push = |node: &Node, expect: Expect, keyed: bool| {
        let Some(text) = node.str() else { return };
        // `patchesStrategicMerge` and plugin lists also take inline YAML.
        if text.contains('\n') || text.trim().is_empty() {
            return;
        }
        // Generator files may be `key=path`.
        let path = if keyed { text.split_once('=').map_or(text, |(_, p)| p) } else { text };
        out.push(PathRef { pos: node.pos, path: path.trim().to_string(), expect });
    };
    for (field, expect) in PATH_LISTS {
        for item in root.get(field).map(Node::items).unwrap_or_default() {
            push(item, *expect, false);
        }
    }
    for (list, field, expect) in ITEM_PATHS {
        for item in root.get(list).map(Node::items).unwrap_or_default() {
            if let Some(node) = item.get(field) {
                push(node, *expect, false);
            }
        }
    }
    for (list, field, expect) in ITEM_PATH_LISTS {
        for item in root.get(list).map(Node::items).unwrap_or_default() {
            for node in item.get(field).map(Node::items).unwrap_or_default() {
                push(node, *expect, *field == "files");
            }
        }
    }
    if let Some(node) = root.at(&["openapi", "path"]) {
        push(node, Expect::Yaml, false);
    }
    out
}

/// A remote base or a URL, which can't be checked locally.
pub fn is_remote(path: &str) -> bool {
    path.contains("://")
        || path.contains("?ref=")
        || ["git@", "github.com/", "gitlab.com/", "bitbucket.org/", "ssh:"].iter().any(|p| path.starts_with(p))
}

/// Where a path leads: the file, or a folder's kustomization.
pub fn resolve(dir: &Path, r: &PathRef) -> Option<PathBuf> {
    if is_remote(&r.path) {
        return None;
    }
    let target = normalize(&dir.join(&r.path));
    if target.is_dir() {
        file_in(&target)
    } else {
        target.is_file().then_some(target)
    }
}

/// Removes `.` and `..` without touching the disk, so `overlay/../base`
/// opens as the same file as `base`.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if out.file_name().is_some() => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Paths that lead nowhere, or to the wrong kind of thing.
pub fn check_paths(dir: &Path, root: &Node) -> Vec<Problem> {
    let mut out = Vec::new();
    for r in path_refs(root).iter().filter(|r| !is_remote(&r.path)) {
        let target = dir.join(&r.path);
        let shown = &r.path;
        let message = match std::fs::metadata(&target) {
            Err(_) => {
                let hint = target
                    .file_name()
                    .and_then(|name| {
                        let siblings = sibling_names(target.parent()?);
                        let name = name.to_string_lossy();
                        schema::closest(&name, siblings.iter().map(String::as_str)).map(String::from)
                    })
                    .map(|n| format!("; did you mean `{n}`?"))
                    .unwrap_or_default();
                format!("`{shown}` does not exist{hint}")
            }
            Ok(m) if m.is_dir() => match r.expect {
                Expect::Yaml | Expect::AnyFile => format!("`{shown}` is a folder; a file is expected here"),
                Expect::Resource | Expect::Dir if file_in(&target).is_none() => {
                    format!("`{shown}` has no kustomization.yaml")
                }
                _ => continue,
            },
            Ok(_) if r.expect == Expect::Dir => format!("`{shown}` is a file; a folder with a kustomization.yaml is expected here"),
            Ok(_) => continue,
        };
        out.push(Problem { pos: r.pos, severity: 1, message });
    }
    out
}

fn sibling_names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|read| read.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

/// Fields kustomize v5 still reads but warns about.
pub fn deprecations(root: &Node) -> Vec<Problem> {
    const DEPRECATED: &[(&str, &str)] = &[
        ("bases", "`bases` is deprecated; list these under `resources`"),
        ("patchesStrategicMerge", "`patchesStrategicMerge` is deprecated; use `patches`"),
        ("patchesJson6902", "`patchesJson6902` is deprecated; use `patches` with a `target`"),
        ("commonLabels", "`commonLabels` is deprecated; use `labels` (with `includeSelectors: true` for the same effect)"),
        ("vars", "`vars` is deprecated; use `replacements`"),
        ("imageTags", "`imageTags` is deprecated; use `images`"),
    ];
    let mut out = Vec::new();
    for (key, _) in root.entries() {
        if let Some((_, message)) = DEPRECATED.iter().find(|(k, _)| *k == key.name) {
            out.push(Problem { pos: key.pos, severity: 2, message: format!("{message} (`kustomize edit fix` migrates it)") });
        }
    }
    for (list, field) in [("configMapGenerator", "env"), ("secretGenerator", "env")] {
        for item in root.get(list).map(Node::items).unwrap_or_default() {
            if let Some((key, _)) = item.entries().iter().find(|(k, _)| k.name == field) {
                out.push(Problem { pos: key.pos, severity: 2, message: "`env` is deprecated; use `envs`".into() });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Path completion

/// The kind of path wanted at the cursor, if it is in a path field.
pub fn path_at(spot: &Spot) -> Option<Expect> {
    match spot {
        Spot::Key { parent, in_item: true, .. } => match parent.as_slice() {
            [field] => PATH_LISTS.iter().find(|(f, _)| f == field).map(|(_, e)| *e),
            [list, field] => ITEM_PATH_LISTS.iter().find(|(l, f, _)| l == list && f == field).map(|(.., e)| *e),
            _ => None,
        },
        Spot::Value { path, .. } => match path.as_slice() {
            [list, field] if list == "openapi" && field == "path" => Some(Expect::Yaml),
            [list, field] => ITEM_PATHS.iter().find(|(l, f, _)| l == list && f == field).map(|(.., e)| *e),
            _ => None,
        },
        _ => None,
    }
}

/// A completion candidate: the text to insert and how to describe it.
#[derive(Debug, PartialEq)]
pub struct Candidate {
    pub insert: String,
    pub label: String,
    pub detail: &'static str,
    /// Lower sorts first.
    pub rank: u8,
}

/// Files and folders next to `typed` (relative to `dir`), for `expect`.
pub fn candidates(dir: &Path, typed: &str, expect: Expect, own_file: Option<&Path>) -> Vec<Candidate> {
    let (sub, prefix) = match typed.rfind('/') {
        Some(i) => (&typed[..=i], &typed[i + 1..]),
        None => ("", typed),
    };
    let base = dir.join(sub);
    let Ok(read) = std::fs::read_dir(&base) else { return Vec::new() };
    let mut out = Vec::new();
    if sub.is_empty() || sub.ends_with("../") {
        out.push(Candidate { insert: format!("{sub}../"), label: "../".into(), detail: "parent folder", rank: 3 });
    }
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') && !prefix.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if own_file.is_some_and(|own| same_file(own, &path)) {
            continue;
        }
        if path.is_dir() {
            match file_in(&path) {
                // A kustomization folder is a complete answer where one is wanted.
                Some(_) if matches!(expect, Expect::Resource | Expect::Dir) => out.push(Candidate {
                    insert: format!("{sub}{name}"),
                    label: name,
                    detail: "folder with a kustomization",
                    rank: 0,
                }),
                _ => out.push(Candidate { insert: format!("{sub}{name}/"), label: format!("{name}/"), detail: "folder", rank: 2 }),
            }
            continue;
        }
        let yaml = [".yaml", ".yml", ".json"].iter().any(|e| name.ends_with(e));
        let wanted = match expect {
            Expect::Dir => false,
            Expect::Resource | Expect::Yaml => yaml && !FILE_NAMES.contains(&name.as_str()),
            Expect::AnyFile => true,
        };
        if wanted {
            out.push(Candidate { insert: format!("{sub}{name}"), label: name, detail: "file", rank: 1 });
        }
    }
    out.sort_by(|a, b| (a.rank, &a.label).cmp(&(b.rank, &b.label)));
    out
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

// ---------------------------------------------------------------------------
// Building

/// `kubectl kustomize <dir>`: the objects the kustomization produces.
pub fn build(kubectl: &Kubectl, dir: &Path, helm: bool) -> Result<String, String> {
    let dir = dir.to_string_lossy().into_owned();
    if dir.starts_with('-') {
        return Err(format!("unusable folder name {dir}"));
    }
    let mut args = vec!["kustomize", dir.as_str()];
    if helm {
        args.push("--enable-helm");
    }
    kubectl.run(&args, None)
}

/// Whether the kustomization inflates Helm charts (needs `--enable-helm`).
pub fn uses_helm(root: &Node) -> bool {
    root.get("helmCharts").is_some()
}

/// Local folders the build reads (canonical), for spotting unsaved edits.
pub fn local_dirs(dir: &Path, root: &Node) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = dir.canonicalize().into_iter().collect();
    for r in path_refs(root).iter().filter(|r| !is_remote(&r.path)) {
        if let Ok(target) = dir.join(&r.path).canonicalize() {
            if target.is_dir() {
                dirs.push(target);
            }
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tree, yaml};

    fn root(src: &str) -> Node {
        let lines = yaml::lines(src);
        let docs = yaml::parse(&lines);
        tree::parse(&lines, &docs[0]).unwrap()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kube-lsp-kustomize-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("base")).unwrap();
        std::fs::create_dir_all(dir.join("overlay")).unwrap();
        std::fs::create_dir_all(dir.join("plain")).unwrap();
        std::fs::write(dir.join("base/kustomization.yaml"), "resources: [deploy.yaml]\n").unwrap();
        std::fs::write(dir.join("base/deploy.yaml"), "kind: Deployment\n").unwrap();
        std::fs::write(dir.join("overlay/patch.yaml"), "kind: Deployment\n").unwrap();
        std::fs::write(dir.join("overlay/app.env"), "A=1\n").unwrap();
        dir
    }

    #[test]
    fn finds_every_kind_of_path() {
        let src = "resources:\n- ../base\n- https://github.com/x/y//z?ref=v1\npatches:\n- path: patch.yaml\n- patch: |-\n    - op: remove\nconfigMapGenerator:\n- name: c\n  files:\n  - cfg=app.env\n  envs: [app.env]\nopenapi:\n  path: schema.json\n";
        let refs: Vec<(usize, String, Expect)> =
            path_refs(&root(src)).into_iter().map(|r| (r.pos.line, r.path, r.expect)).collect();
        assert_eq!(
            refs,
            vec![
                (1, "../base".into(), Expect::Resource),
                (2, "https://github.com/x/y//z?ref=v1".into(), Expect::Resource),
                (4, "patch.yaml".into(), Expect::Yaml),
                (10, "app.env".into(), Expect::AnyFile),
                (11, "app.env".into(), Expect::AnyFile),
                (13, "schema.json".into(), Expect::Yaml),
            ]
        );
    }

    #[test]
    fn reports_missing_and_wrong_paths() {
        let dir = temp_dir("check");
        let overlay = dir.join("overlay");
        let src = "resources:\n- ../base\n- ../plain\n- ../bse\n- github.com/org/repo\ncomponents:\n- patch.yaml\npatches:\n- path: patch.yml\n- path: patch.yaml\n";
        let got: Vec<(usize, String)> =
            check_paths(&overlay, &root(src)).into_iter().map(|p| (p.pos.line, p.message)).collect();
        assert_eq!(
            got,
            vec![
                (2, "`../plain` has no kustomization.yaml".to_string()),
                (3, "`../bse` does not exist; did you mean `base`?".into()),
                (6, "`patch.yaml` is a file; a folder with a kustomization.yaml is expected here".into()),
                (8, "`patch.yml` does not exist; did you mean `patch.yaml`?".into()),
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resolves_to_clean_paths() {
        let dir = temp_dir("resolve");
        let r = |path: &str| PathRef { pos: Pos { line: 0, start: 0, end: 0 }, path: path.into(), expect: Expect::Resource };
        let overlay = dir.join("overlay");
        assert_eq!(resolve(&overlay, &r("../base")), Some(dir.join("base").join("kustomization.yaml")));
        assert_eq!(resolve(&overlay, &r("./patch.yaml")), Some(overlay.join("patch.yaml")));
        assert_eq!(resolve(&overlay, &r("missing.yaml")), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn flags_deprecated_fields() {
        let src = "bases:\n- ../base\ncommonLabels:\n  app: web\nconfigMapGenerator:\n- name: c\n  env: a.env\n";
        let got: Vec<usize> = deprecations(&root(src)).into_iter().map(|p| p.pos.line).collect();
        assert_eq!(got, vec![0, 2, 6]);
    }

    #[test]
    fn validates_fields_with_the_builtin_schema() {
        let src = "apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\nnamespace: web\nresourses:\n- a.yaml\nimages:\n- name: nginx\n  newTag: \"1.27\"\nreplicas:\n- name: web\n  count: many\nconfigMapGenerator:\n- name: c\n  behavior: merge\n";
        let got: Vec<(usize, String)> = schema()
            .unwrap()
            .validate(KIND, &root(src), false)
            .into_iter()
            .map(|p| (p.pos.line, p.message))
            .collect();
        assert_eq!(
            got,
            vec![
                (3, "unknown field `resourses`; did you mean `resources`?".to_string()),
                (10, "`count` should be an integer, not a string".into()),
            ]
        );
    }

    #[test]
    fn knows_which_fields_hold_paths() {
        let at = |src: &str, line: usize, col: usize| {
            let lines = yaml::lines(src);
            let docs = yaml::parse(&lines);
            schema::spot(&lines, &docs[0], line, col).and_then(|s| path_at(&s))
        };
        assert_eq!(at("resources:\n- ../ba\n", 1, 7), Some(Expect::Resource));
        assert_eq!(at("resources:\n  - \n", 1, 4), Some(Expect::Resource));
        assert_eq!(at("components:\n- \n", 1, 2), Some(Expect::Dir));
        assert_eq!(at("patches:\n- path: \n", 1, 8), Some(Expect::Yaml));
        assert_eq!(at("configMapGenerator:\n- name: c\n  files:\n  - a\n", 3, 5), Some(Expect::AnyFile));
        assert_eq!(at("namespace: \n", 0, 11), None);
    }

    #[test]
    fn offers_files_and_folders() {
        let dir = temp_dir("complete");
        let overlay = dir.join("overlay");
        let labels = |typed: &str, expect: Expect| -> Vec<String> {
            candidates(&overlay, typed, expect, None).into_iter().map(|c| c.insert).collect()
        };
        assert_eq!(labels("", Expect::Resource), vec!["patch.yaml", "../"]);
        assert_eq!(labels("../", Expect::Resource), vec!["../base", "../overlay/", "../plain/", "../../"]);
        assert_eq!(labels("../", Expect::Dir), vec!["../base", "../overlay/", "../plain/", "../../"]);
        assert_eq!(labels("", Expect::AnyFile), vec!["app.env", "patch.yaml", "../"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
