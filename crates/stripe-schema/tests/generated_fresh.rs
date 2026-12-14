//! The committed `src/generated/` equals what the generator makes from the vendored specs.
//!
//! With `DUCTKIT_REGEN=1` the test writes the files instead of comparing them.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::path::Path;

use ductkit_stripe_codegen::{ALLOWLIST, REGENERATE, SpecInput, diff_dir, generate, write_dir};
use ductkit_stripe_schema::ApiVersion;

fn module(v: ApiVersion) -> &'static str {
    match v {
        ApiVersion::Acacia => "acacia",
        ApiVersion::Dahlia => "dahlia",
        ApiVersion::Endive => "endive",
    }
}

#[test]
fn generated_code_is_fresh() {
    let specs: Vec<SpecInput<'_>> = ApiVersion::ALL
        .iter()
        .map(|&v| SpecInput {
            module: module(v),
            json: v.spec_json(),
        })
        .collect();
    let files = generate(&specs, ALLOWLIST);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/generated");
    if std::env::var_os("DUCTKIT_REGEN").is_some_and(|v| v == "1") {
        write_dir(&dir, &files).unwrap();
        return;
    }
    let problems = diff_dir(&dir, &files);
    assert!(
        problems.is_empty(),
        "src/generated/ is out of date with the vendored specs:\n  {}\nregenerate with: {REGENERATE}",
        problems.join("\n  ")
    );
}
