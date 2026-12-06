//! `ductkit-stripe-codegen write|check`: regenerates or checks
//! `crates/stripe-schema/src/generated/` from the vendored specs in
//! `crates/stripe-schema/openapi/`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ductkit_stripe_codegen::{ALLOWLIST, SpecInput, diff_dir, generate, write_dir};

fn main() -> ExitCode {
    let mode = std::env::args().nth(1);
    let schema = Path::new(env!("CARGO_MANIFEST_DIR")).join("../stripe-schema");
    let files = generate_from(&schema.join("openapi"));
    let dir = schema.join("src/generated");
    match mode.as_deref() {
        Some("write") => {
            write_dir(&dir, &files).expect("cannot write the generated files");
            ExitCode::SUCCESS
        }
        Some("check") => {
            let problems = diff_dir(&dir, &files);
            if problems.is_empty() {
                return ExitCode::SUCCESS;
            }
            eprintln!("src/generated/ is out of date:");
            for p in problems {
                eprintln!("  {p}");
            }
            ExitCode::FAILURE
        }
        _ => {
            eprintln!("usage: ductkit-stripe-codegen write|check");
            ExitCode::from(2)
        }
    }
}

/// Generates from every `<date>.<name>.json` in `openapi`, oldest first by file name; the
/// module of each is `<name>`.
fn generate_from(openapi: &Path) -> std::collections::BTreeMap<String, String> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(openapi)
        .expect("cannot read the openapi directory")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    paths.sort();
    let specs: Vec<(String, String)> = paths
        .iter()
        .map(|p| {
            let stem = p.file_stem().unwrap().to_string_lossy();
            let module = stem.rsplit('.').next().unwrap().to_string();
            (
                module,
                std::fs::read_to_string(p).expect("cannot read a spec"),
            )
        })
        .collect();
    let inputs: Vec<SpecInput<'_>> = specs
        .iter()
        .map(|(module, json)| SpecInput { module, json })
        .collect();
    generate(&inputs, ALLOWLIST)
}
