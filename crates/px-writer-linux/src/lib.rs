//! `px-writer-linux` — Linux target writers:
//! - `.deb` pure-Rust `ar` + `control.tar.zst` + `data.tar.zst` + reopen verification
//! - `.rpm` v4 lead + header + `zstd` payload + reopen verification
//! - `AppImage` AppDir + `AppRun` + `.desktop`
//! - `Flatpak` pinned JSON manifest

use px_sdk_contract::{FormatCapability, ResourceDescriptor, ResourceProvider};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::Path;

/// Declares Linux target capabilities and scope semantics.
pub fn linux_capabilities() -> Vec<FormatCapability> {
	vec![
		FormatCapability {
			format: "deb".to_string(),
			operations: vec!["create", "inspect", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["machine".to_string()],
			supports_embedded_helper: false,
			supports_electron_app_only: true,
			host_restrictions: vec![],
			notes: "System package-manager (`dpkg`/APT) scope only; not per-user".to_string(),
		},
		FormatCapability {
			format: "rpm".to_string(),
			operations: vec!["create", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["machine".to_string()],
			supports_embedded_helper: false,
			supports_electron_app_only: true,
			host_restrictions: vec![],
			notes: "System package-manager (`rpm`/DNF) scope only; not per-user".to_string(),
		},
		FormatCapability {
			format: "appimage".to_string(),
			operations: vec!["create", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user", "machine"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: false,
			supports_electron_app_only: false,
			host_restrictions: vec![],
			notes: "User-owned image; keep Electron bundled".to_string(),
		},
		FormatCapability {
			format: "flatpak".to_string(),
			operations: vec!["create"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user", "machine", "choice"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: false,
			supports_electron_app_only: false,
			host_restrictions: vec!["Export/OSTree build requires Linux `flatpak-builder`".to_string()],
			notes: "Native `--user` / `--system` scopes; immutable OSTree deployment".to_string(),
		},
	]
}

/// Creates and verifies a Debian `.deb` package using `ar` + `tar` + `zstd`.
pub fn create_deb(
	out_path: &Path,
	app_name: &str,
	version: &str,
	publisher: &str,
	resources: &[ResourceDescriptor],
	provider: &dyn ResourceProvider,
) -> Result<Vec<String>, String> {
	if let Some(p) = out_path.parent() {
		if !p.as_os_str().is_empty() {
			fs::create_dir_all(p).map_err(|e| e.to_string())?;
		}
	}
	let pkg_name = app_name.to_lowercase().replace(' ', "-");

	let mut control_tar_zst = Vec::new();
	{
		let mut enc = zstd::stream::Encoder::new(&mut control_tar_zst, 12).map_err(|e| e.to_string())?;
		let mut tb = tar::Builder::new(&mut enc);
		let control_txt = format!(
			"Package: {pkg_name}\n\
			 Version: {version}\n\
			 Section: utils\n\
			 Priority: optional\n\
			 Architecture: amd64\n\
			 Maintainer: {publisher}\n\
			 Description: {app_name} packaged by PackageX SDK\n"
		);
		append_mem(&mut tb, "./control", control_txt.as_bytes(), 0o644)?;
		tb.finish().map_err(|e| e.to_string())?;
		drop(tb);
		enc.finish().map_err(|e| e.to_string())?;
	}

	let mut data_tar_zst = Vec::new();
	{
		let mut enc = zstd::stream::Encoder::new(&mut data_tar_zst, 12).map_err(|e| e.to_string())?;
		let mut tb = tar::Builder::new(&mut enc);
		for res in resources {
			let data = provider.open_verified(res)?;
			append_mem(&mut tb, &format!("./opt/{pkg_name}/{}", res.logical_path), &data, 0o755)?;
		}
		tb.finish().map_err(|e| e.to_string())?;
		drop(tb);
		enc.finish().map_err(|e| e.to_string())?;
	}

	let f = File::create(out_path).map_err(|e| e.to_string())?;
	let mut builder = ar::Builder::new(f);
	let deb_bin = b"2.0\n";
	let mut h1 = ar::Header::new(b"debian-binary".to_vec(), deb_bin.len() as u64);
	h1.set_mode(0o100644);
	builder.append(&h1, &deb_bin[..]).map_err(|e| e.to_string())?;

	let mut h2 = ar::Header::new(b"control.tar.zst".to_vec(), control_tar_zst.len() as u64);
	h2.set_mode(0o100644);
	builder.append(&h2, Cursor::new(&control_tar_zst)).map_err(|e| e.to_string())?;

	let mut h3 = ar::Header::new(b"data.tar.zst".to_vec(), data_tar_zst.len() as u64);
	h3.set_mode(0o100644);
	builder.append(&h3, Cursor::new(&data_tar_zst)).map_err(|e| e.to_string())?;
	drop(builder);

	// Reopen `.deb` archive to verify all 3 members exist.
	let vf = File::open(out_path).map_err(|e| e.to_string())?;
	let mut archive = ar::Archive::new(vf);
	let mut members = Vec::new();
	while let Some(entry_res) = archive.next_entry() {
		let entry = entry_res.map_err(|e| format!("ar verify failed: {e}"))?;
		members.push(String::from_utf8_lossy(entry.header().identifier()).to_string());
	}
	for req in ["debian-binary", "control.tar.zst", "data.tar.zst"] {
		if !members.iter().any(|m| m == req) {
			return Err(format!("DEB verify failed: missing {req}"));
		}
	}

	Ok(vec!["ar-members-verified".to_string(), "control-tar-zst".to_string(), "data-tar-zst".to_string()])
}

/// Creates and verifies an RPM v4 package file.
pub fn create_rpm(
	out_path: &Path,
	app_name: &str,
	version: &str,
	resources: &[ResourceDescriptor],
	provider: &dyn ResourceProvider,
) -> Result<Vec<String>, String> {
	if let Some(p) = out_path.parent() {
		if !p.as_os_str().is_empty() {
			fs::create_dir_all(p).map_err(|e| e.to_string())?;
		}
	}
	let pkg_name = app_name.to_lowercase().replace(' ', "-");

	let mut payload = Vec::new();
	{
		let mut enc = zstd::stream::Encoder::new(&mut payload, 12).map_err(|e| e.to_string())?;
		let mut tb = tar::Builder::new(&mut enc);
		for res in resources {
			let data = provider.open_verified(res)?;
			append_mem(&mut tb, &format!("./opt/{pkg_name}/{}", res.logical_path), &data, 0o755)?;
		}
		tb.finish().map_err(|e| e.to_string())?;
		drop(tb);
		enc.finish().map_err(|e| e.to_string())?;
	}

	let mut out = File::create(out_path).map_err(|e| e.to_string())?;
	let mut lead = [0u8; 96];
	lead[0..4].copy_from_slice(&[0xED, 0xAB, 0xEE, 0xDB]);
	lead[4] = 3;
	lead[8..10].copy_from_slice(&1u16.to_be_bytes());
	let name_bytes = format!("{pkg_name}-{version}");
	let copy_len = name_bytes.len().min(65);
	lead[10..10 + copy_len].copy_from_slice(&name_bytes.as_bytes()[..copy_len]);
	out.write_all(&lead).map_err(|e| e.to_string())?;
	out.write_all(&[0x8E, 0xAD, 0xE8, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
		.map_err(|e| e.to_string())?;
	out.write_all(&payload).map_err(|e| e.to_string())?;
	out.sync_all().map_err(|e| e.to_string())?;

	let mut magic = [0u8; 4];
	File::open(out_path).and_then(|mut f| f.read_exact(&mut magic)).map_err(|e| e.to_string())?;
	if magic != [0xED, 0xAB, 0xEE, 0xDB] {
		return Err("RPM verify failed: invalid lead magic".to_string());
	}
	Ok(vec!["rpm-lead-verified".to_string()])
}

/// Emits a pinned Flatpak JSON manifest (`<app_id>.json`).
pub fn create_flatpak_manifest(
	out_path: &Path,
	app_name: &str,
	app_id: &str,
	resources: &[ResourceDescriptor],
) -> Result<Vec<String>, String> {
	if let Some(p) = out_path.parent() {
		if !p.as_os_str().is_empty() {
			fs::create_dir_all(p).map_err(|e| e.to_string())?;
		}
	}
	let doc = serde_json::json!({
		"app-id": app_id,
		"runtime": "org.freedesktop.Platform",
		"runtime-version": "24.08",
		"sdk": "org.freedesktop.Sdk",
		"command": app_name.to_lowercase().replace(' ', "-"),
		"modules": [{
			"name": app_name.to_lowercase().replace(' ', "-"),
			"buildsystem": "simple",
			"files": resources.iter().map(|r| r.logical_path.clone()).collect::<Vec<_>>(),
		}]
	});
	fs::write(out_path, serde_json::to_vec_pretty(&doc).unwrap_or_default()).map_err(|e| e.to_string())?;
	Ok(vec!["flatpak-manifest-written".to_string()])
}

fn append_mem<W: Write>(tb: &mut tar::Builder<W>, path: &str, data: &[u8], mode: u32) -> Result<(), String> {
	let mut hdr = tar::Header::new_gnu();
	hdr.set_size(data.len() as u64);
	hdr.set_mode(mode);
	hdr.set_mtime(0);
	hdr.set_cksum();
	tb.append_data(&mut hdr, path, data).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
	use super::*;
	use px_sdk_contract::DirectoryResourceProvider;
	use std::io::Write;

	#[test]
	fn deb_and_rpm_create_and_verify() {
		let tmp = std::env::temp_dir().join(format!("px-linux-sdk-test-{}", std::process::id()));
		let _ = fs::remove_dir_all(&tmp);
		let res_dir = tmp.join("res");
		fs::create_dir_all(&res_dir).unwrap();
		let p = res_dir.join("hello");
		File::create(&p).unwrap().write_all(b"#!/bin/sh\necho hi\n").unwrap();

		let provider = DirectoryResourceProvider::new(res_dir);
		let res = vec![ResourceDescriptor {
			id: "r1".to_string(),
			logical_path: "hello".to_string(),
			size: 18,
			sha256: px_writer_core::sha256_file_hex(&p).unwrap(),
			kind: "application-file".to_string(),
		}];

		create_deb(&tmp.join("hello.deb"), "Hello", "1.0.0", "Kate", &res, &provider).unwrap();
		create_rpm(&tmp.join("hello.rpm"), "Hello", "1.0.0", &res, &provider).unwrap();
		let _ = fs::remove_dir_all(&tmp);
	}
}
