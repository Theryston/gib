use std::fs;
use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn edit_manifest(repository: &Path, sequence: u64, edit: impl FnOnce(&mut Value)) {
    edit_generation(repository, sequence, |generation| {
        let digest = generation["snapshot"].as_str().unwrap();
        let mut manifest = serde_json::from_slice(
            &fs::read(repository.join(format!("snapshot-{digest}"))).unwrap(),
        )
        .unwrap();
        edit(&mut manifest);
        let payload = serde_json::to_vec(&manifest).unwrap();
        let digest: String = Sha256::digest(&payload)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        fs::write(repository.join(format!("snapshot-{digest}")), payload).unwrap();
        generation["snapshot"] = Value::String(digest);
    });
}

pub fn edit_generation(repository: &Path, sequence: u64, edit: impl FnOnce(&mut Value)) {
    let path = repository.join(format!("generation-{sequence:020}"));
    let original = fs::read(&path).unwrap();
    let mut generation = serde_json::from_slice(&original[32..]).unwrap();
    edit(&mut generation);
    let payload = serde_json::to_vec(&generation).unwrap();
    fs::write(
        path,
        [Sha256::digest(&payload).as_slice(), &payload].concat(),
    )
    .unwrap();
}
