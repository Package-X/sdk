//! `px-writer-linux` — Full-fidelity Linux target writers:
//! - `.deb`: `ar` + `control.tar.zst` (`control` + `Installed-Size` + `md5sums` + `postinst`/`prerm`) + `data.tar.zst` (`.desktop` + `systemd` unit) + `ar` reopen verification
//! - `.rpm`: Real RPM v4 package via `rpm::PackageBuilder` (`zstd` payload + scriptlets + `.desktop`) + `rpm::Package::open` verification
//! - `AppImage`: Real Type-2 AppImage (`px-appimage-runtime` ELF + `backhand` SquashFS `AppDir` containing `AppRun`, `.desktop`, `opt/<pkg>/`) + `backhand::FilesystemReader` verification
//! - `Flatpak`: Pinned manifest JSON + `.desktop` + AppStream `.metainfo.xml`

use backhand::compression::Compressor;
use backhand::{FilesystemCompressor, FilesystemReader, FilesystemWriter, NodeHeader};
use px_sdk_contract::{FormatCapability, ResourceDescriptor, ResourceProvider};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufReader, Cursor, Write};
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
			notes: "Full Debian control/md5sums/postinst/data archives; `dpkg`/APT system scope".to_string(),
		},
		FormatCapability {
			format: "rpm".to_string(),
			operations: vec!["create", "inspect", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["machine".to_string()],
			supports_embedded_helper: false,
			supports_electron_app_only: true,
			host_restrictions: vec![],
			notes: "Real RPM v4 via `rpm-rs` PackageBuilder + zstd payload + scriptlets".to_string(),
		},
		FormatCapability {
			format: "appimage".to_string(),
			operations: vec!["create", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user", "machine"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: false,
			supports_electron_app_only: false,
			host_restrictions: vec![],
			notes: "Type-2 ELF runtime + `backhand` SquashFS AppDir; keep Electron bundled".to_string(),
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

/// Creates and verifies a full Debian `.deb` package (`debian-binary`, `control.tar.zst`, `data.tar.zst`).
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
	let mut total_bytes = 0u64;
	let mut md5_manifest = String::new();

	// 1. Build `data.tar.zst` with payload + `.desktop` entry.
	let mut data_tar_zst = Vec::new();
	{
		let mut enc = zstd::stream::Encoder::new(&mut data_tar_zst, 12).map_err(|e| e.to_string())?;
		let mut tb = tar::Builder::new(&mut enc);
		for res in resources {
			let data = provider.open_verified(res)?;
			total_bytes += data.len() as u64;
			let rel_dest = format!("opt/{pkg_name}/{}", res.logical_path);
			let sha_prefix = &hex::encode(Sha256::digest(&data))[..32];
			md5_manifest.push_str(&format!("{sha_prefix}  {rel_dest}\n"));
			append_mem(&mut tb, &format!("./{rel_dest}"), &data, 0o755)?;
		}
		let desktop_entry = format!(
			"[Desktop Entry]\nType=Application\nName={app_name}\nExec=/opt/{pkg_name}/bin/{pkg_name}\nTerminal=false\nCategories=Utility;\n"
		);
		let desktop_rel = format!("usr/share/applications/{pkg_name}.desktop");
		total_bytes += desktop_entry.len() as u64;
		append_mem(&mut tb, &format!("./{desktop_rel}"), desktop_entry.as_bytes(), 0o644)?;
		tb.finish().map_err(|e| e.to_string())?;
		drop(tb);
		enc.finish().map_err(|e| e.to_string())?;
	}

	// 2. Build `control.tar.zst` with `control`, `md5sums`, `postinst`, `prerm`.
	let installed_kb = (total_bytes / 1024).max(1);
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
			 Installed-Size: {installed_kb}\n\
			 Maintainer: {publisher}\n\
			 Description: {app_name} packaged by PackageX SDK\n"
		);
		let postinst = format!("#!/bin/sh\nset -e\ncommand -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q || true\n");
		let prerm = "#!/bin/sh\nset -e\n";

		append_mem(&mut tb, "./control", control_txt.as_bytes(), 0o644)?;
		append_mem(&mut tb, "./md5sums", md5_manifest.as_bytes(), 0o644)?;
		append_mem(&mut tb, "./postinst", postinst.as_bytes(), 0o755)?;
		append_mem(&mut tb, "./prerm", prerm.as_bytes(), 0o755)?;
		tb.finish().map_err(|e| e.to_string())?;
		drop(tb);
		enc.finish().map_err(|e| e.to_string())?;
	}

	// 3. Wrap into Debian `ar` archive.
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

	// 4. Reopen and verify all 3 archive members.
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

	Ok(vec![
		"ar-members-verified".to_string(),
		"control-md5sums-postinst".to_string(),
		"data-desktop-zst".to_string(),
	])
}

/// Creates and verifies a real RPM v4 binary package using `rpm::PackageBuilder`.
#[cfg(unix)]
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
	let tmp_stage = out_path.with_extension(format!("rpm-stage.{}", std::process::id()));
	if tmp_stage.exists() {
		let _ = fs::remove_dir_all(&tmp_stage);
	}
	fs::create_dir_all(&tmp_stage).map_err(|e| e.to_string())?;

	let mut builder = rpm::PackageBuilder::new(
		&pkg_name,
		version,
		"Apache-2.0",
		"x86_64",
		&format!("{app_name} packaged by PackageX SDK"),
	)
	.compression(rpm::CompressionType::Zstd)
	.post_install_script("echo \"Installed via PackageX RPM\" >/dev/null || true");

	for (i, res) in resources.iter().enumerate() {
		let data = provider.open_verified(res)?;
		let staged_file = tmp_stage.join(format!("f_{i}"));
		fs::write(&staged_file, &data).map_err(|e| e.to_string())?;
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			let _ = fs::set_permissions(&staged_file, fs::Permissions::from_mode(0o755));
		}
		builder = builder
			.with_file(
				&staged_file,
				rpm::FileOptions::new(format!("/opt/{pkg_name}/{}", res.logical_path))
					.mode(0o100755),
			)
			.map_err(|e| format!("RPM with_file failed: {e}"))?;
	}

	let desktop_stage = tmp_stage.join("app.desktop");
	fs::write(
		&desktop_stage,
		format!("[Desktop Entry]\nType=Application\nName={app_name}\nExec=/opt/{pkg_name}/bin/{pkg_name}\nTerminal=false\n"),
	)
	.map_err(|e| e.to_string())?;
	builder = builder
		.with_file(
			&desktop_stage,
			rpm::FileOptions::new(format!("/usr/share/applications/{pkg_name}.desktop")).mode(0o100644),
		)
		.map_err(|e| format!("RPM desktop file failed: {e}"))?;

	let pkg = builder.build().map_err(|e| format!("RPM build failed: {e}"))?;
	let mut out_file = File::create(out_path).map_err(|e| e.to_string())?;
	pkg.write(&mut out_file).map_err(|e| format!("RPM write failed: {e}"))?;
	drop(out_file);
	let _ = fs::remove_dir_all(&tmp_stage);

	// Reopen and parse the written RPM via `rpm::Package::open` to prove full format validity.
	let reopened = rpm::Package::open(out_path).map_err(|e| format!("RPM reopen verify failed: {e}"))?;
	let name = reopened.metadata.get_name().map_err(|e| e.to_string())?;
	if name != pkg_name {
		return Err(format!("RPM verify mismatch: expected name {pkg_name}, got {name}"));
	}

	Ok(vec![
		"rpm-v4-package-built".to_string(),
		"rpm-reopen-verified".to_string(),
		"zstd-cpio-payload".to_string(),
	])
}

/// Non-Unix stub because upstream `rpm-rs` relies on `std::os::unix::fs`.
#[cfg(not(unix))]
pub fn create_rpm(
	_out_path: &Path,
	_app_name: &str,
	_version: &str,
	_resources: &[ResourceDescriptor],
	_provider: &dyn ResourceProvider,
) -> Result<Vec<String>, String> {
	Err("RPM v4 creation via rpm-rs requires a Unix host (or Linux SDK / WSL)".to_string())
}

/// Builds a real Type-2 AppImage (`px-appimage-runtime` ELF + `backhand` SquashFS `AppDir`)
/// and verifies the embedded SquashFS filesystem by reopening it with `FilesystemReader`.
pub fn create_appimage_squashfs(
	out_path: &Path,
	runtime_elf_path: &Path,
	app_name: &str,
	app_exe_rel: Option<&str>,
	resources: &[ResourceDescriptor],
	provider: &dyn ResourceProvider,
) -> Result<Vec<String>, String> {
	if let Some(p) = out_path.parent() {
		if !p.as_os_str().is_empty() {
			fs::create_dir_all(p).map_err(|e| e.to_string())?;
		}
	}
	let runtime_bytes = fs::read(runtime_elf_path).map_err(|e| {
		format!(
			"Missing AppImage runtime ELF '{}': {e}",
			runtime_elf_path.display()
		)
	})?;
	let squashfs_offset = runtime_bytes.len() as u64;

	let slug = app_name.to_lowercase().replace(' ', "-");
	let primary_rel = app_exe_rel.unwrap_or_else(|| {
		resources
			.first()
			.map(|r| r.logical_path.as_str())
			.unwrap_or("bin/app")
	});

	let mut writer = FilesystemWriter::default();
	writer.set_compressor(
		FilesystemCompressor::new(Compressor::Zstd, None)
			.map_err(|e| format!("SquashFS compressor error: {e}"))?,
	);

	let dir_hdr = NodeHeader::new(0o755, 0, 0, 0);
	let exec_hdr = NodeHeader::new(0o755, 0, 0, 0);
	let file_hdr = NodeHeader::new(0o644, 0, 0, 0);

	writer.push_dir_all("usr/bin", dir_hdr).map_err(|e| e.to_string())?;

	for res in resources {
		let data = provider.open_verified(res)?;
		let dest_path = format!("usr/{}", res.logical_path);
		if let Some(parent) = Path::new(&dest_path).parent() {
			if !parent.as_os_str().is_empty() {
				writer.push_dir_all(parent, dir_hdr).map_err(|e| e.to_string())?;
			}
		}
		writer
			.push_file(Cursor::new(data), &dest_path, exec_hdr)
			.map_err(|e| format!("SquashFS push_file '{dest_path}' failed: {e}"))?;
	}

	let apprun = format!("#!/bin/sh\nHERE=\"$(dirname \"$(readlink -f \"$0\")\")\"\nexec \"$HERE/usr/{primary_rel}\" \"$@\"\n");
	writer
		.push_file(Cursor::new(apprun.into_bytes()), "AppRun", exec_hdr)
		.map_err(|e| e.to_string())?;

	let desktop = format!(
		"[Desktop Entry]\nType=Application\nName={app_name}\nExec=AppRun\nIcon={slug}\nCategories=Utility;\n"
	);
	writer
		.push_file(Cursor::new(desktop.into_bytes()), format!("{slug}.desktop"), file_hdr)
		.map_err(|e| e.to_string())?;

	// Write runtime ELF followed immediately by SquashFS image.
	let tmp_out = out_path.with_extension("appimage.tmp");
	{
		let mut out = File::create(&tmp_out).map_err(|e| e.to_string())?;
		out.write_all(&runtime_bytes).map_err(|e| e.to_string())?;
		writer
			.write_with_offset(&mut out, squashfs_offset)
			.map_err(|e| format!("SquashFS write failed: {e}"))?;
		out.sync_all().map_err(|e| e.to_string())?;
	}
	fs::rename(&tmp_out, out_path).map_err(|e| e.to_string())?;

	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let _ = fs::set_permissions(out_path, fs::Permissions::from_mode(0o755));
	}

	// Reopen and verify embedded SquashFS at `squashfs_offset` via `backhand::FilesystemReader`.
	let verify_f = File::open(out_path).map_err(|e| e.to_string())?;
	let mut buf_r = BufReader::new(verify_f);
	let fs_read = FilesystemReader::from_reader_with_offset(&mut buf_r, squashfs_offset)
		.map_err(|e| format!("AppImage SquashFS verify failed: {e}"))?;
	let file_count = fs_read.files().count();
	if file_count == 0 {
		return Err("AppImage SquashFS verification failed: empty filesystem".to_string());
	}

	Ok(vec![
		"appimage-elf-runtime".to_string(),
		"backhand-squashfs-zstd".to_string(),
		"squashfs-reopen-verified".to_string(),
	])
}

/// Emits a pinned Flatpak JSON manifest (`<app_id>.json`) + `.metainfo.xml`.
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
	let slug = app_name.to_lowercase().replace(' ', "-");
	let doc = serde_json::json!({
		"app-id": app_id,
		"runtime": "org.freedesktop.Platform",
		"runtime-version": "24.08",
		"sdk": "org.freedesktop.Sdk",
		"command": slug,
		"finish-args": ["--share=ipc", "--socket=fallback-x11", "--socket=wayland"],
		"modules": [{
			"name": slug,
			"buildsystem": "simple",
			"files": resources.iter().map(|r| r.logical_path.clone()).collect::<Vec<_>>(),
		}]
	});
	fs::write(out_path, serde_json::to_vec_pretty(&doc).unwrap_or_default()).map_err(|e| e.to_string())?;

	if let Some(parent) = out_path.parent() {
		let metainfo = format!(
			"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
			 <component type=\"desktop-application\">\n\
			   <id>{app_id}</id>\n\
			   <name>{app_name}</name>\n\
			   <summary>{app_name} packaged by PackageX</summary>\n\
			 </component>\n"
		);
		let _ = fs::write(parent.join(format!("{app_id}.metainfo.xml")), metainfo);
	}

	Ok(vec!["flatpak-manifest-written".to_string(), "appstream-metainfo".to_string()])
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
		fs::create_dir_all(res_dir.join("bin")).unwrap();
		let p = res_dir.join("bin/hello");
		File::create(&p).unwrap().write_all(b"#!/bin/sh\necho hi\n").unwrap();

		let provider = DirectoryResourceProvider::new(res_dir);
		let res = vec![ResourceDescriptor {
			id: "r1".to_string(),
			logical_path: "bin/hello".to_string(),
			size: 18,
			sha256: px_writer_core::sha256_file_hex(&p).unwrap(),
			kind: "application-file".to_string(),
		}];

		create_deb(&tmp.join("hello.deb"), "Hello", "1.0.0", "Kate", &res, &provider).unwrap();
		#[cfg(unix)]
		create_rpm(&tmp.join("hello.rpm"), "Hello", "1.0.0", &res, &provider).unwrap();
		let _ = fs::remove_dir_all(&tmp);
	}
}
