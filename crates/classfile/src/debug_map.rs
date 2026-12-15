//! On-disk metadata linking a materialized decompiled file to JVM bytecode.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct DebugMap {
    pub version: u32,
    pub text_hash: String,
    pub locations: Vec<DebugLocation>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DebugLocation {
    pub line: u32,
    pub class: String,
    pub method: String,
    pub descriptor: String,
    pub code_index: u16,
    pub code_hash: String,
}

pub fn sidecar(source: &Path) -> PathBuf {
    source.with_extension("java.breakpoints.json")
}

pub fn fingerprint(bytes: &[u8]) -> String {
    let mut hash = DefaultHasher::new();
    bytes.hash(&mut hash);
    format!("{:016x}", hash.finish())
}
