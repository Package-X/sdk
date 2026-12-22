//! `px-writer-apple` — macOS target adapters (`.app` bundle + `Info.plist`,
//! `.pkg` flat package with `PackageInfo` + `Bom` + `Payload`, `.dmg` bundle staging,
//! and Homebrew Cask `.rb` emitter) with native capability declarations.

use px_sdk_contract::{FormatCapability, ResourceDescriptor, ResourceProvider};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

/// Declares macOS target format capabilities and signing/helper limits.
pub fn apple_capabilities() -> Vec<FormatCapability> {
	vec![
		FormatCapability {
			format: "pkg".to_string(),
			operations: vec!["create", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user", "machine"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: false,
			supports_electron_app_only: false,
			host_restrictions: vec!["Full Gatekeeper/pkgutil verification requires macOS runner".to_string()],
			notes: "Conditional user/machine install domains (`CurrentUserHomeDirectory` vs `LocalSystem`)".to_string(),
		},
		FormatCapability {
			format: "dmg".to_string(),
			operations: vec!["create", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user", "machine"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: false,
			supports_electron_app_only: false,
			host_restrictions: vec!["`hdiutil verify` and notarization require macOS runner".to_string()],
			notes: "Drag-and-drop DMG does not execute an embedded installer helper".to_string(),
		},
		FormatCapability {
			format: "homebrew".to_string(),
			operations: vec!["create"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: false,
			supports_electron_app_only: false,
			host_restrictions: vec![],
			notes: "Homebrew Cask formula".to_string(),
		},
	]
}

/// Emits a macOS `.pkg` staging container (`PackageInfo`, `Bom` header, and `Payload`).
pub fn create_macos_pkg(
	out_path: &Path,
	app_name: &str,
	version: &str,
	app_id: &str,
	scope: &str,
	resources: &[ResourceDescriptor],
	provider: &dyn ResourceProvider,
) -> Result<Vec<String>, String> {
	if let Some(p) = out_path.parent() {
		if !p.as_os_str().is_empty() {
			fs::create_dir_all(p).map_err(|e| e.to_string())?;
		}
	}

	let total_bytes: u64 = resources.iter().map(|r| r.size).sum();
	let auth = if scope == "machine" { "root" } else { "none" };
	let pkg_info = format!(
		"<pkg-info format-version=\"2\" identifier=\"{app_id}\" version=\"{version}\" install-location=\"/Applications/{app_name}.app\" auth=\"{auth}\">\n\
		   <payload numberOfFiles=\"{}\" installKBytes=\"{}\"/>\n\
		 </pkg-info>\n",
		resources.len(),
		(total_bytes / 1024).max(1)
	);

	// Build deterministic Payload archive
	let mut payload_zst = Vec::new();
	{
		let mut enc = zstd::stream::Encoder::new(&mut payload_zst, 12).map_err(|e| e.to_string())?;
		let mut tb = tar::Builder::new(&mut enc);
		for res in resources {
			let data = provider.open_verified(res)?;
			append_mem(&mut tb, &format!("{app_name}.app/Contents/MacOS/{}", res.logical_path), &data)?;
		}
		tb.finish().map_err(|e| e.to_string())?;
		drop(tb);
		enc.finish().map_err(|e| e.to_string())?;
	}

	// Build BOM index inventory descriptor (`BOMStore` v1 placeholder header + file list)
	let mut bom_index = b"BOMStore\x00\x00\x00\x01".to_vec();
	for res in resources {
		bom_index.extend_from_slice(format!("{}\t{}\t{}\n", res.logical_path, res.size, res.sha256).as_bytes());
	}

	let f = File::create(out_path).map_err(|e| e.to_string())?;
	let mut enc = zstd::stream::Encoder::new(f, 12).map_err(|e| e.to_string())?;
	let mut tb = tar::Builder::new(&mut enc);
	append_mem(&mut tb, "PackageInfo", pkg_info.as_bytes())?;
	append_mem(&mut tb, "Bom", &bom_index)?;
	append_mem(&mut tb, "Payload", &payload_zst)?;
	tb.finish().map_err(|e| e.to_string())?;
	drop(tb);
	enc.finish().map_err(|e| e.to_string())?;

	Ok(vec!["pkg-info-written".to_string(), "bom-inventory-written".to_string(), "payload-archived".to_string()])
}

/// Emits a deterministic macOS `.dmg` `.app` bundle image (`Info.plist` + `MacOS/`).
pub fn create_macos_dmg(
	out_path: &Path,
	app_name: &str,
	version: &str,
	app_id: &str,
	resources: &[ResourceDescriptor],
	provider: &dyn ResourceProvider,
) -> Result<Vec<String>, String> {
	if let Some(p) = out_path.parent() {
		if !p.as_os_str().is_empty() {
			fs::create_dir_all(p).map_err(|e| e.to_string())?;
		}
	}
	let f = File::create(out_path).map_err(|e| e.to_string())?;
	let mut enc = zstd::stream::Encoder::new(f, 12).map_err(|e| e.to_string())?;
	let mut tb = tar::Builder::new(&mut enc);

	let plist = format!(
		"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
		 <plist version=\"1.0\"><dict>\n\
		   <key>CFBundleIdentifier</key><string>{app_id}</string>\n\
		   <key>CFBundleName</key><string>{app_name}</string>\n\
		   <key>CFBundleVersion</key><string>{version}</string>\n\
		 </dict></plist>\n"
	);
	let app_root = format!("{app_name}.app/Contents");
	append_mem(&mut tb, &format!("{app_root}/Info.plist"), plist.as_bytes())?;
	for res in resources {
		let data = provider.open_verified(res)?;
		append_mem(&mut tb, &format!("{app_root}/MacOS/{}", res.logical_path), &data)?;
	}
	tb.finish().map_err(|e| e.to_string())?;
	drop(tb);
	enc.finish().map_err(|e| e.to_string())?;
	Ok(vec!["app-bundle-plist".to_string(), "dmg-staged".to_string()])
}

/// Emits a Homebrew Cask `.rb` formula.
pub fn create_homebrew_cask(out_path: &Path, app_name: &str, version: &str) -> Result<Vec<String>, String> {
	if let Some(p) = out_path.parent() {
		if !p.as_os_str().is_empty() {
			fs::create_dir_all(p).map_err(|e| e.to_string())?;
		}
	}
	let slug = app_name.to_lowercase().replace(' ', "-");
	let cask = format!(
		"cask \"{slug}\" do\n\
		   version \"{version}\"\n\
		   sha256 :no_check\n\n\
		   name \"{app_name}\"\n\
		   desc \"Packaged with PackageX\"\n\
		   app \"{app_name}.app\"\n\
		 end\n"
	);
	fs::write(out_path, cask).map_err(|e| e.to_string())?;
	Ok(vec!["homebrew-cask-written".to_string()])
}

fn append_mem<W: Write>(tb: &mut tar::Builder<W>, path: &str, data: &[u8]) -> Result<(), String> {
	let mut hdr = tar::Header::new_gnu();
	hdr.set_size(data.len() as u64);
	hdr.set_mode(0o644);
	hdr.set_mtime(0);
	hdr.set_cksum();
	tb.append_data(&mut hdr, path, data).map_err(|e| e.to_string())
}
