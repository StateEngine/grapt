use std::path::PathBuf;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn sealed_type_boundary_calls_have_one_production_owner() -> Result<(), Box<dyn std::error::Error>>
{
    let roots = [
        workspace_root().join("crates/grapt-product/src"),
        workspace_root().join("crates/grapt-runtime/src"),
        workspace_root().join("crates/grapt-api/src"),
    ];
    let files = rust_files(&roots, 4_096)?;
    let expected = [
        "SettledRestorePlan::settle_at_provider_boundary(",
        "CheckpointRestoreAuthorityLease::issue_at_boundary(",
        "PlanPreconditionObservation::observe_at_provider_boundary(",
        "RestoreRescue::captured_at_provider_boundary(",
        "self.provider.apply_restore(admission)",
    ];
    for needle in expected {
        let occurrences = files
            .iter()
            .map(std::fs::read_to_string)
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .map(|source| source.matches(needle).count())
            .sum::<usize>();
        assert_eq!(
            occurrences, 1,
            "{needle} must have exactly one production owner"
        );
    }
    Ok(())
}

fn rust_files(
    roots: &[PathBuf],
    maximum: usize,
) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let mut pending = roots.to_vec();
    let mut files = Vec::new();
    while let Some(path) = pending.pop() {
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().and_then(|name| name.to_str()) != Some("tests") {
                    pending.push(path);
                }
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
                files.push(path);
                if files.len() > maximum {
                    return Err("Rust source inventory exceeded its bound".into());
                }
            }
        }
    }
    files.sort();
    Ok(files)
}
