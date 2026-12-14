//! namako-gate scenario check runner (nydus-cis).
//!
//! Clerc legs run with cwd = the run-local naia tree, and the cargo shim
//! refuses manifests outside that cwd — so the sibling namako gate cannot
//! be invoked by manifest path from the leg argv (which must also start
//! with `cargo`). This runner locates the run-local root (parent of the
//! naia tree, where sibling checkouts sit) from `CARGO_MANIFEST_DIR` and
//! runs both namako gates from there. Adapters go through the gate's
//! whitespace-split adapter command (`cargo run`), so no pool target
//! path is assumed.
//!
//! The leg is a `cargo test` leg, not `cargo run`: the shim rebases a
//! relative `--manifest-path` (cwd becomes the manifest's directory, the
//! path becomes its leaf) and Clerc's cargo-run split-binding arm does
//! not compose with that rebase, so a run leg ends UNKNOWN at reconcile
//! (nydus-cis, job f5897d736e7ce). A test leg binds by the exact-match
//! arm, which accounts for the rebase.

use std::path::PathBuf;
use std::process::Command;

fn run(cmd: &mut Command) -> Result<(), Box<dyn std::error::Error>> {
    let status = cmd.status()?;
    if !status.success() {
        return Err(format!("command failed: {status}").into());
    }
    Ok(())
}

fn copy_tree(from: &PathBuf, to: &PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    if to.exists() {
        std::fs::remove_dir_all(to)?;
    }
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn gate(
    run_root: &PathBuf,
    naia_root: &PathBuf,
    specs: &PathBuf,
    adapter_manifest: &str,
    adapter_bin: &str,
    adapter_features: &str,
    artifacts: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // --bin is explicit: the runner bin in this crate makes a bare
    // `cargo run --manifest-path test/npa/Cargo.toml` ambiguous.
    // --locked: adapters must not rewrite their lockfiles in-tree.
    let adapter = format!(
        "cargo run --locked -q --manifest-path {} --bin {adapter_bin} {adapter_features} --",
        naia_root.join(adapter_manifest).display()
    );
    run(Command::new("cargo")
        .args([
            "run",
            "--locked",
            "-q",
            "--manifest-path",
            &run_root.join("namako/cli/Cargo.toml").display().to_string(),
            "--",
            "gate",
            "-s",
            &specs.display().to_string(),
            "-a",
            &adapter,
            "--artifacts-dir",
            &naia_root.join(artifacts).display().to_string(),
            "--auto-cert",
        ])
        .current_dir(run_root))
}

fn run_all() -> Result<(), Box<dyn std::error::Error>> {
    // CARGO_MANIFEST_DIR = <run_root>/naia/test/npa (this crate).
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let naia_root = manifest_dir
        .parent()
        .and_then(|test_dir| test_dir.parent())
        .ok_or("manifest dir has no naia root")?
        .to_path_buf();
    let run_root = naia_root
        .parent()
        .ok_or("naia root has no run-local parent")?
        .to_path_buf();
    std::fs::create_dir_all(naia_root.join("target/namako-gate"))?;
    // The gate runs against scratch copies of the specs under target/
    // (gitignored): --auto-cert writes certification.json into the specs
    // dir, and a relayed leg that mutates the submitter tree receipts
    // source_drift (tree-hash judged, nydus-6p2) and ends UNKNOWN.
    let scratch = naia_root.join("target/namako-gate-src");
    let specs = scratch.join("specs");
    copy_tree(&naia_root.join("test/specs"), &specs)?;
    gate(
        &run_root,
        &naia_root,
        &specs,
        "test/npa/Cargo.toml",
        "naia_npa",
        "--features e2e_debug",
        "target/namako-gate/specs",
    )?;
    let bevy_specs = scratch.join("bevy_specs");
    copy_tree(&naia_root.join("test/bevy_specs"), &bevy_specs)?;
    gate(
        &run_root,
        &naia_root,
        &bevy_specs,
        "test/bevy_npa/Cargo.toml",
        "naia_bevy_npa",
        "",
        "target/namako-gate/bevy_specs",
    )?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    run_all()
}

#[test]
fn namako_gate_scenarios() {
    run_all().expect("namako gate over all naia scenarios");
}
