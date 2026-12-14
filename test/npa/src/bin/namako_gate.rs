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

fn gate(
    run_root: &PathBuf,
    naia_root: &PathBuf,
    specs: &str,
    adapter_manifest: &str,
    adapter_bin: &str,
    artifacts: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // --bin is explicit: the runner bin in this crate makes a bare
    // `cargo run --manifest-path test/npa/Cargo.toml` ambiguous.
    let adapter = format!(
        "cargo run -q --manifest-path {} --bin {adapter_bin} --",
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
            &naia_root.join(specs).display().to_string(),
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
    gate(
        &run_root,
        &naia_root,
        "test/specs",
        "test/npa/Cargo.toml",
        "naia_npa",
        "target/namako-gate/specs",
    )?;
    gate(
        &run_root,
        &naia_root,
        "test/bevy_specs",
        "test/bevy_npa/Cargo.toml",
        "naia_bevy_npa",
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
