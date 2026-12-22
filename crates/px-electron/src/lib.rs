//! `px-electron` — Passive Electron app detection, app/runtime layout separation
//! (preserving original executable and paths with zero PackageX launcher), and
//! opaque authenticated `PKX_ELECTRON_REF_V1` control block encoding/verification.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use walkdir::WalkDir;

pub const ELECTRON_REF_MAGIC: &[u8; 19] = b"PKX_ELECTRON_REF_V1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DetectionConfidence {
	High,
	Medium,
	Uncertain,
}

/// Passive Electron distribution inspection result (never executes app code).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElectronDetection {
	pub is_electron: bool,
	pub confidence: DetectionConfidence,
	pub electron_version: Option<String>,
	pub original_executable: Option<String>,
	pub has_asar: bool,
	pub has_unpacked: bool,
	pub native_modules: Vec<String>,
	pub app_files: Vec<String>,
	pub runtime_files: Vec<String>,
}

/// Logical runtime reference encoded inside `PKX_ELECTRON_REF_V1` (never shipped as loose `.ref.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElectronRuntimeRef {
	pub schema_version: u32,
	pub electron_version: String,
	pub target_os: String,
	pub target_arch: String,
	pub artifact_url: String,
	pub expected_bytes: u64,
	pub artifact_sha256: String,
	pub runtime_tree_sha256: String,
	pub layout_slots: Vec<RuntimeSlotMapping>,
	pub app_payload_sha256: String,
	pub installer_layout_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeSlotMapping {
	pub slot_id: String,
	pub relative_path: String,
}

/// Format capability check for app-only Electron runtime restoration (`plan/architecture/electron.md`).
pub fn supports_app_only_restoration(format: &str) -> bool {
	matches!(format, "exe" | "msi" | "deb" | "rpm")
}

/// Passively inspects a packaged directory or source folder for Electron layout and metadata.
pub fn detect_electron_distribution(root: &Path) -> Result<ElectronDetection, String> {
	if !root.is_dir() {
		return Err(format!("'{}' is not a directory", root.display()));
	}

	let resources_dir = root.join("resources");
	let has_asar = resources_dir.join("app.asar").is_file();
	let has_app_dir = resources_dir.join("app").is_dir();
	let has_unpacked = resources_dir.join("app.asar.unpacked").is_dir();

	let mut electron_version = read_electron_version_from_package_json(&root.join("package.json"))
		.or_else(|| read_electron_version_from_package_json(&resources_dir.join("app/package.json")));
	if electron_version.is_none() && root.join("version").is_file() {
		electron_version = fs::read_to_string(root.join("version"))
			.ok()
			.map(|s| s.trim().trim_start_matches('v').to_string());
	}

	let mut app_files = Vec::new();
	let mut runtime_files = Vec::new();
	let mut native_modules = Vec::new();
	let mut original_executable = None;

	let runtime_markers = [
		"icudtl.dat",
		"v8_context_snapshot.bin",
		"snapshot_blob.bin",
		"chrome_100_percent.pak",
		"resources.pak",
		"libffmpeg.so",
		"ffmpeg.dll",
		"libEGL.so",
		"libGLESv2.so",
	];

	for entry in WalkDir::new(root).into_iter().filter_map(Result::ok) {
		if !entry.file_type().is_file() {
			continue;
		}
		let rel = entry
			.path()
			.strip_prefix(root)
			.unwrap_or(entry.path())
			.to_string_lossy()
			.replace('\\', "/");

		if rel.ends_with(".node") {
			native_modules.push(rel.clone());
		}

		let file_name = entry.file_name().to_string_lossy();
		if !rel.contains('/') && (file_name.ends_with(".exe") || file_name == "electron" || is_exec_file(entry.path())) {
			if original_executable.is_none() && !file_name.contains("crashpad") {
				original_executable = Some(rel.clone());
			}
		}

		if rel.starts_with("resources/app") {
			app_files.push(rel);
		} else if runtime_markers.iter().any(|m| file_name == *m)
			|| rel.starts_with("locales/")
			|| file_name.ends_with(".pak")
			|| file_name.ends_with(".dll")
			|| file_name.ends_with(".so")
		{
			runtime_files.push(rel);
		} else {
			app_files.push(rel);
		}
	}

	app_files.sort();
	runtime_files.sort();
	native_modules.sort();

	let is_electron = has_asar || has_app_dir || !runtime_files.is_empty();
	let confidence = if (has_asar || has_app_dir) && electron_version.is_some() {
		DetectionConfidence::High
	} else if is_electron {
		DetectionConfidence::Medium
	} else {
		DetectionConfidence::Uncertain
	};

	Ok(ElectronDetection {
		is_electron,
		confidence,
		electron_version,
		original_executable,
		has_asar,
		has_unpacked,
		native_modules,
		app_files,
		runtime_files,
	})
}

fn read_electron_version_from_package_json(path: &Path) -> Option<String> {
	let raw = fs::read_to_string(path).ok()?;
	let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
	for sect in ["devDependencies", "dependencies"] {
		if let Some(v) = val.get(sect).and_then(|d| d.get("electron")).and_then(|s| s.as_str()) {
			return Some(v.trim_start_matches(['^', '~', 'v']).to_string());
		}
	}
	None
}

fn is_exec_file(path: &Path) -> bool {
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		fs::metadata(path).map(|m| (m.permissions().mode() & 0o111) != 0).unwrap_or(false)
	}
	#[cfg(not(unix))]
	{
		let _ = path;
		false
	}
}

/// Encodes `ElectronRuntimeRef` into an opaque AEAD-authenticated `PKX_ELECTRON_REF_V1`
/// control block bound to `installer_layout_id`.
pub fn encode_protected_control_block(
	runtime_ref: &ElectronRuntimeRef,
	layout_auth_key: &[u8; 32],
) -> Result<Vec<u8>, String> {
	if runtime_ref.artifact_url.contains("latest") {
		return Err("Electron artifact_url must be exact version-pinned, never floating 'latest'".to_string());
	}
	let json = serde_json::to_vec(runtime_ref).map_err(|e| e.to_string())?;
	let mut nonce = [0u8; 24];
	OsRng.fill_bytes(&mut nonce);

	let cipher = XChaCha20Poly1305::new(layout_auth_key.into());
	let aad = format!(
		"PKX_ELECTRON_REF_V1:{}:{}",
		runtime_ref.installer_layout_id, runtime_ref.app_payload_sha256
	);
	let ct = cipher
		.encrypt(
			XNonce::from_slice(&nonce),
			Payload {
				msg: &json,
				aad: aad.as_bytes(),
			},
		)
		.map_err(|e| format!("Control block AEAD failed: {e}"))?;

	let mut out = Vec::with_capacity(19 + 24 + 4 + ct.len());
	out.extend_from_slice(ELECTRON_REF_MAGIC);
	out.extend_from_slice(&nonce);
	out.extend_from_slice(&(ct.len() as u32).to_le_bytes());
	out.extend_from_slice(&ct);
	Ok(out)
}

/// Authenticates and decodes a `PKX_ELECTRON_REF_V1` control block inside the installer helper.
pub fn decode_protected_control_block(
	block: &[u8],
	layout_auth_key: &[u8; 32],
	expected_layout_id: &str,
	expected_app_payload_sha256: &str,
) -> Result<ElectronRuntimeRef, String> {
	if block.len() < 47 || &block[0..19] != ELECTRON_REF_MAGIC {
		return Err("Invalid PKX_ELECTRON_REF_V1 control block magic".to_string());
	}
	let nonce = &block[19..43];
	let ct_len = u32::from_le_bytes(block[43..47].try_into().unwrap()) as usize;
	if block.len() < 47 + ct_len {
		return Err("Truncated PKX_ELECTRON_REF_V1 control block".to_string());
	}
	let ct = &block[47..47 + ct_len];
	let aad = format!("PKX_ELECTRON_REF_V1:{expected_layout_id}:{expected_app_payload_sha256}");

	let cipher = XChaCha20Poly1305::new(layout_auth_key.into());
	let pt = cipher
		.decrypt(
			XNonce::from_slice(nonce),
			Payload {
				msg: ct,
				aad: aad.as_bytes(),
			},
		)
		.map_err(|_| "Control block AEAD authentication failed".to_string())?;

	serde_json::from_slice(&pt).map_err(|e| format!("Corrupt ElectronRuntimeRef: {e}"))
}

/// Derives a layout-bound key from installer identity metadata.
pub fn derive_layout_key(app_id: &str, layout_id: &str) -> [u8; 32] {
	let mut h = Sha256::new();
	h.update(b"PKX_ELECTRON_LAYOUT_KEY");
	h.update(app_id.as_bytes());
	h.update(layout_id.as_bytes());
	h.finalize().into()
}

/// Helper to render base64 control block preview for build diagnostics.
pub fn control_block_b64(block: &[u8]) -> String {
	BASE64.encode(block)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn detect_electron_and_seal_control_block() {
		let tmp = std::env::temp_dir().join(format!("px-electron-test-{}", std::process::id()));
		let _ = fs::remove_dir_all(&tmp);
		fs::create_dir_all(tmp.join("resources/app")).unwrap();
		fs::write(tmp.join("resources/app.asar"), b"asar-bytes").unwrap();
		fs::write(tmp.join("icudtl.dat"), b"icu").unwrap();
		fs::write(
			tmp.join("package.json"),
			r#"{"name":"my-electron-app","devDependencies":{"electron":"33.2.0"}}"#,
		)
		.unwrap();

		let det = detect_electron_distribution(&tmp).unwrap();
		assert!(det.is_electron);
		assert_eq!(det.confidence, DetectionConfidence::High);
		assert_eq!(det.electron_version.as_deref(), Some("33.2.0"));
		assert!(det.runtime_files.contains(&"icudtl.dat".to_string()));

		let key = derive_layout_key("com.example.electron", "layout-1");
		let r = ElectronRuntimeRef {
			schema_version: 1,
			electron_version: "33.2.0".to_string(),
			target_os: "linux".to_string(),
			target_arch: "x86_64".to_string(),
			artifact_url: "https://github.com/electron/electron/releases/download/v33.2.0/electron-v33.2.0-linux-x64.zip".to_string(),
			expected_bytes: 100_000_000,
			artifact_sha256: "a".repeat(64),
			runtime_tree_sha256: "b".repeat(64),
			layout_slots: vec![RuntimeSlotMapping {
				slot_id: "electron-runtime-main".to_string(),
				relative_path: "icudtl.dat".to_string(),
			}],
			app_payload_sha256: "c".repeat(64),
			installer_layout_id: "layout-1".to_string(),
		};
		let block = encode_protected_control_block(&r, &key).unwrap();
		let dec = decode_protected_control_block(&block, &key, "layout-1", &"c".repeat(64)).unwrap();
		assert_eq!(dec.electron_version, "33.2.0");
		assert!(decode_protected_control_block(&block, &key, "tampered", &"c".repeat(64)).is_err());
		let _ = fs::remove_dir_all(&tmp);
	}
}
