use sha2::{Digest, Sha256};

/// Every vendored spec: its file under `openapi/`, its `info.version`, size and SHA-256.
const SPECS: &[(&str, &str, usize, &str)] = &[
    (
        "spec3.json",
        "2026-11-18.endive",
        5_190_895,
        "e1fd0c9ed163b6ec53594ac30d60b251d7cef5a0ee911760bc89cdceafbe227b",
    ),
    (
        "spec3.2026-08-26.dahlia.json",
        "2026-08-26.dahlia",
        4_518_735,
        "2c31317cdff103e4495b5b3501004d9ddc0af61f43b0ab819e2db392eef008f6",
    ),
    (
        "spec3.2025-02-24.acacia.json",
        "2025-02-24.acacia",
        6_823_874,
        "1199cc3c55746cb73b7be5c67b6e41f9b30b6ac428ca6c6d5ac904fa0f7b6acd",
    ),
];

fn read(file: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("openapi")
        .join(file);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn vendored_specs_are_the_pinned_files() {
    for (file, _, size, sha256) in SPECS {
        let bytes = read(file);
        assert_eq!(bytes.len(), *size, "{file}");
        let hex: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hex, *sha256, "{file}");
    }
}

#[test]
fn vendored_spec_version_is_pinned() {
    let spec: serde_json::Value = serde_json::from_slice(&read("spec3.json")).unwrap();
    assert_eq!(
        spec["info"]["version"],
        ductkit_stripe_mock::PINNED_API_VERSION
    );
}

/// One spec per supported version, each saying it is that version; the pinned one first.
#[test]
fn every_supported_version_has_its_spec() {
    let versions: Vec<&str> = SPECS.iter().map(|(_, version, _, _)| *version).collect();
    assert_eq!(versions, ductkit_stripe_mock::SUPPORTED_API_VERSIONS);
    for (file, version, _, _) in SPECS {
        let spec: serde_json::Value = serde_json::from_slice(&read(file)).unwrap();
        assert_eq!(spec["info"]["version"], *version, "{file}");
    }
}
