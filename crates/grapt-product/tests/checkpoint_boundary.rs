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

const ALLOWED_USE_PREFIXES: &[&str] = &[
    "crate::checkpoint::",
    "super::",
    "self::",
    "engine::",
    "journal::",
    "model::",
    "ports::",
    "record::",
    "std::",
    "core::",
    "alloc::",
    "grapt_types::",
    "serde::",
    "serde_json::",
    "sha2::",
    "thiserror::",
];

const FORBIDDEN_PATH_TOKENS: &[&str] = &[
    "crate::dogfood",
    "crate::compose",
    "crate::server",
    "crate::stateengine",
    "crate::toolchain",
    "grapt_runtime",
    "grapt_provider",
    "grapt_store",
    "grapt_api",
    "grapt_service",
    "grapt_session",
    "grapt_permission",
    "grapt_sandbox",
    "grapt_plugin",
    "grapt_mcp",
    "grapt_shell",
    "grapt_worktree",
];

#[test]
fn checkpoint_module_stays_isolated_from_product_and_runtime_internals(
) -> Result<(), Box<dyn std::error::Error>> {
    let checkpoint_root = workspace_root().join("crates/grapt-product/src/checkpoint");
    let mut files = rust_files(&[checkpoint_root], 64)?;
    files.push(workspace_root().join("crates/grapt-product/src/checkpoint.rs"));

    let mut violations = Vec::new();
    for path in files {
        let source = std::fs::read_to_string(&path)?;
        for (idx, line) in source.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if let Some(use_target) = strip_use_prefix(trimmed) {
                if !ALLOWED_USE_PREFIXES
                    .iter()
                    .any(|allowed| use_target.starts_with(allowed))
                {
                    violations.push(format!(
                        "{}:{}: disallowed import `{use_target}`",
                        path.display(),
                        idx + 1
                    ));
                }
            }
            for forbidden in FORBIDDEN_PATH_TOKENS {
                if trimmed.contains(forbidden) {
                    violations.push(format!(
                        "{}:{}: forbidden reference `{forbidden}`",
                        path.display(),
                        idx + 1
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "checkpoint module broke dependency isolation:\n{}",
        violations.join("\n")
    );
    Ok(())
}

fn strip_use_prefix(line: &str) -> Option<&str> {
    let rest = if let Some(after) = line.strip_prefix("use ") {
        after
    } else if let Some(after) = line.strip_prefix("pub use ") {
        after
    } else {
        let after = line.strip_prefix("pub(")?;
        let (_, after_vis) = after.split_once(") use ")?;
        after_vis
    };
    Some(rest.trim_start())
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
