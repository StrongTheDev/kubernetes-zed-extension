//! Helm charts are left to the Helm extension. Zed opens chart templates as
//! YAML unless the user maps them to Helm, and Go templates aren't valid
//! manifests, so they are recognised here and left alone.

use std::path::Path;

/// `Chart.yaml`, or a file under a chart's `templates/` folder.
pub fn is_chart_file(path: &Path) -> bool {
    if path.file_name().is_some_and(|n| n == "Chart.yaml" || n == "Chart.lock") {
        return true;
    }
    chart_root(path).is_some()
}

/// The chart a template belongs to: the parent of the nearest `templates`
/// folder that has a `Chart.yaml` next to it.
pub fn chart_root(path: &Path) -> Option<&Path> {
    path.ancestors()
        .skip(1)
        .filter(|dir| dir.file_name().is_some_and(|n| n == "templates"))
        .filter_map(Path::parent)
        .find(|chart| chart.join("Chart.yaml").is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_chart_files() {
        let dir = std::env::temp_dir().join(format!("kube-lsp-helm-{}", std::process::id()));
        let chart = dir.join("mychart");
        std::fs::create_dir_all(chart.join("templates/tests")).unwrap();
        std::fs::create_dir_all(dir.join("plain/templates")).unwrap();
        std::fs::write(chart.join("Chart.yaml"), "apiVersion: v2\nname: mychart\nversion: 0.1.0\n").unwrap();

        assert!(is_chart_file(&chart.join("Chart.yaml")));
        assert!(is_chart_file(&chart.join("templates/deployment.yaml")));
        assert!(is_chart_file(&chart.join("templates/tests/test-connection.yaml")));
        assert_eq!(chart_root(&chart.join("templates/tests/t.yaml")), Some(chart.as_path()));
        assert!(!is_chart_file(&chart.join("values.yaml")));
        assert!(!is_chart_file(&chart.join("crds/crd.yaml")));
        assert!(!is_chart_file(&dir.join("plain/templates/deployment.yaml")));
        let _ = std::fs::remove_dir_all(dir);
    }
}
