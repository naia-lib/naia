//! namako-gate scenario check runner (nydus-cis).
//!
//! Clerc legs run with cwd = the run-local naia tree, and the cargo shim
//! refuses manifests outside that cwd — so the sibling namako gate cannot
//! be invoked by manifest path from the leg argv (which must also start
//! with `cargo`). This runner cds to the parent of the naia tree (the
//! run-local root, where sibling checkouts sit) and runs both namako
//! gates from there. Adapters go through the gate's whitespace-split
//! adapter command (`cargo run`), so no pool target path is assumed.

use std::process::Command;

fn run(cmd: &mut Command) -> Result<(), Box<dyn std::error::Error>> {
    let status = cmd.status()?;
    if !status.success() {
        return Err(format!("command failed: {status}").into());
    }
    Ok(())
}

fn gate(specs: &str, adapter_manifest: &str, artifacts: &str) -> Result<(), Box<dyn std::error::Error>> {
    let adapter = format!("cargo run -q --manifest-path {adapter_manifest} --");
    run(
        Command::new("cargo")
            .args([
                "run",
                "--locked",
                "-q",
                "--manifest-path",
                "namako/cli/Cargo.toml",
                "--",
                "gate",
                "-s",
                specs,
                "-a",
                &adapter,
                "--artifacts-dir",
                artifacts,
                "--auto-cert",
            ])
            .current_dir(".."),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all("target/namako-gate")?;
    gate(
        "naia/test/specs",
        "naia/test/npa/Cargo.toml",
        "naia/target/namako-gate/specs",
    )?;
    gate(
        "naia/test/bevy_specs",
        "naia/test/bevy_npa/Cargo.toml",
        "naia/target/namako-gate/bevy_specs",
    )?;
    Ok(())
}
