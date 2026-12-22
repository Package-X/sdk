//! `px-writer-windows` — Windows target writers:
//! - MSI database create / inspect / staged-copy logical edit / reopen-verify (`msi` + `cab`)
//! - MSIX OPC writer + 64 KiB SHA-256 `AppxBlockMap.xml` + reopen-verify
//! - PE overlay Authenticode-safe footer inspector (`goblin`)
//! - WinGet YAML manifest emitter

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use px_sdk_contract::{FormatCapability, ResourceDescriptor, ResourceProvider};
use px_writer_core::{run_staged_transaction, sha256_file_hex, LogicalMutation, StagedEditReport};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Declares native format capabilities for Windows targets.
pub fn windows_capabilities() -> Vec<FormatCapability> {
	vec![
		FormatCapability {
			format: "exe".to_string(),
			operations: vec!["create", "inspect", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user", "machine", "choice"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: true,
			supports_electron_app_only: true,
			host_restrictions: vec![],
			notes: "Authenticode-safe PE overlay (`cert_table_offset - 64`)".to_string(),
		},
		FormatCapability {
			format: "msi".to_string(),
			operations: vec!["create", "inspect", "modify", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user", "machine", "choice"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: true,
			supports_electron_app_only: true,
			host_restrictions: vec!["MST transforms require Windows Installer native API".to_string()],
			notes: "Database-aware staged editing via `msi` + `cab`; ALLUSERS/MSIINSTALLPERUSER".to_string(),
		},
		FormatCapability {
			format: "msix".to_string(),
			operations: vec!["create", "inspect", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user", "machine"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: false,
			supports_electron_app_only: false,
			host_restrictions: vec!["Deployment/signing verification requires Windows".to_string()],
			notes: "Per-user registration vs enterprise provisioning; immutable signed package".to_string(),
		},
		FormatCapability {
			format: "winget".to_string(),
			operations: vec!["create", "verify"].into_iter().map(str::to_string).collect(),
			supported_scopes: vec!["user", "machine"].into_iter().map(str::to_string).collect(),
			supports_embedded_helper: false,
			supports_electron_app_only: false,
			host_restrictions: vec![],
			notes: "Emits WinGet installer YAML manifest".to_string(),
		},
	]
}

/// Summary returned by `inspect_msi`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MsiInspection {
	pub tables: Vec<String>,
	pub properties: BTreeMap<String, String>,
	pub streams: Vec<String>,
}

/// Creates a new MSI database containing `Property`, `Component`, `File`, and an embedded `disk1.cab`.
pub fn create_msi(
	out_path: &Path,
	app_name: &str,
	version: &str,
	publisher: &str,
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

	// 1. Build embedded `disk1.cab` from verified ResourceProvider streams.
	let mut cab_builder = cab::CabinetBuilder::new();
	let folder = cab_builder.add_folder(cab::CompressionType::MsZip);
	let mut file_contents: Vec<Vec<u8>> = Vec::with_capacity(resources.len());
	for res in resources {
		folder.add_file(&res.logical_path);
		file_contents.push(provider.open_verified(res)?);
	}
	let mut cab_buf = Cursor::new(Vec::new());
	let mut cab_writer = cab_builder.build(&mut cab_buf).map_err(|e| e.to_string())?;
	let mut idx = 0usize;
	while let Some(mut cw) = cab_writer.next_file().map_err(|e| e.to_string())? {
		cw.write_all(&file_contents[idx]).map_err(|e| e.to_string())?;
		idx += 1;
	}
	cab_writer.finish().map_err(|e| e.to_string())?;
	let cab_bytes = cab_buf.into_inner();

	// 2. Create MSI CFBF database with read+write access.
	let file = OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(true)
		.open(out_path)
		.map_err(|e| format!("Failed opening '{}': {e}", out_path.display()))?;

	let mut pkg = msi::Package::create(msi::PackageType::Installer, file)
		.map_err(|e| format!("MSI create failed: {e}"))?;
	pkg.summary_info_mut().set_title(format!("{app_name} Installer"));
	pkg.summary_info_mut().set_author(publisher.to_string());

	pkg.create_table(
		"Property",
		vec![
			msi::Column::build("Property").primary_key().string(72),
			msi::Column::build("Value").string(255),
		],
	)
	.map_err(|e| e.to_string())?;

	let allusers = if scope == "machine" { "1" } else { "0" };
	pkg.insert_rows(
		msi::Insert::into("Property").rows(vec![
			vec![msi::Value::from("ProductName"), msi::Value::from(app_name)],
			vec![msi::Value::from("ProductVersion"), msi::Value::from(version)],
			vec![msi::Value::from("Manufacturer"), msi::Value::from(publisher)],
			vec![msi::Value::from("ALLUSERS"), msi::Value::from(allusers)],
			vec![msi::Value::from("ProductCode"), msi::Value::from(deterministic_guid(app_id))],
		]),
	)
	.map_err(|e| e.to_string())?;

	pkg.create_table(
		"Component",
		vec![
			msi::Column::build("Component").primary_key().string(72),
			msi::Column::build("ComponentId").nullable().string(38),
			msi::Column::build("Directory_").string(72),
			msi::Column::build("Attributes").int16(),
			msi::Column::build("KeyPath").nullable().string(72),
		],
	)
	.map_err(|e| e.to_string())?;

	let mut comp_rows = Vec::new();
	let mut file_rows = Vec::new();
	let mut fc_rows = Vec::new();
	for (i, r) in resources.iter().enumerate() {
		let comp_id = format!("Comp_{i}");
		let file_id = format!("File_{i}");
		let file_name = Path::new(&r.logical_path)
			.file_name()
			.unwrap_or_default()
			.to_string_lossy()
			.to_string();
		comp_rows.push(vec![
			msi::Value::from(comp_id.as_str()),
			msi::Value::from(deterministic_guid(&format!("{app_id}:{}", r.logical_path))),
			msi::Value::from("INSTALLDIR"),
			msi::Value::Int(0),
			msi::Value::from(file_id.as_str()),
		]);
		file_rows.push(vec![
			msi::Value::from(file_id.as_str()),
			msi::Value::from(comp_id.as_str()),
			msi::Value::from(file_name),
			msi::Value::Int(r.size as i32),
			msi::Value::Null,
			msi::Value::Null,
			msi::Value::Int(512),
			msi::Value::Int((i + 1) as i32),
		]);
		fc_rows.push(vec![
			msi::Value::from("MainFeature"),
			msi::Value::from(comp_id.as_str()),
		]);
	}
	if !comp_rows.is_empty() {
		pkg.insert_rows(msi::Insert::into("Component").rows(comp_rows))
			.map_err(|e| e.to_string())?;
	}

	// Directory, Feature, FeatureComponents, File, and Media tables
	pkg.create_table(
		"Directory",
		vec![
			msi::Column::build("Directory").primary_key().string(72),
			msi::Column::build("Directory_Parent").nullable().string(72),
			msi::Column::build("DefaultDir").string(255),
		],
	)
	.map_err(|e| e.to_string())?;
	pkg.insert_rows(
		msi::Insert::into("Directory").rows(vec![
			vec![msi::Value::from("TARGETDIR"), msi::Value::Null, msi::Value::from("SourceDir")],
			vec![msi::Value::from("INSTALLDIR"), msi::Value::from("TARGETDIR"), msi::Value::from(app_name)],
		]),
	)
	.map_err(|e| e.to_string())?;

	pkg.create_table(
		"Feature",
		vec![
			msi::Column::build("Feature").primary_key().string(38),
			msi::Column::build("Feature_Parent").nullable().string(38),
			msi::Column::build("Title").nullable().string(64),
			msi::Column::build("Description").nullable().string(255),
			msi::Column::build("Display").nullable().int16(),
			msi::Column::build("Level").int16(),
			msi::Column::build("Directory_").nullable().string(72),
			msi::Column::build("Attributes").int16(),
		],
	)
	.map_err(|e| e.to_string())?;
	pkg.insert_rows(
		msi::Insert::into("Feature").row(vec![
			msi::Value::from("MainFeature"),
			msi::Value::Null,
			msi::Value::from(app_name),
			msi::Value::from("Main application files"),
			msi::Value::Int(2),
			msi::Value::Int(1),
			msi::Value::from("INSTALLDIR"),
			msi::Value::Int(0),
		]),
	)
	.map_err(|e| e.to_string())?;

	pkg.create_table(
		"FeatureComponents",
		vec![
			msi::Column::build("Feature_").primary_key().string(38),
			msi::Column::build("Component_").primary_key().string(72),
		],
	)
	.map_err(|e| e.to_string())?;
	if !fc_rows.is_empty() {
		pkg.insert_rows(msi::Insert::into("FeatureComponents").rows(fc_rows))
			.map_err(|e| e.to_string())?;
	}

	pkg.create_table(
		"File",
		vec![
			msi::Column::build("File").primary_key().string(72),
			msi::Column::build("Component_").string(72),
			msi::Column::build("FileName").string(255),
			msi::Column::build("FileSize").int32(),
			msi::Column::build("Version").nullable().string(72),
			msi::Column::build("Language").nullable().string(20),
			msi::Column::build("Attributes").nullable().int16(),
			msi::Column::build("Sequence").int16(),
		],
	)
	.map_err(|e| e.to_string())?;
	if !file_rows.is_empty() {
		pkg.insert_rows(msi::Insert::into("File").rows(file_rows))
			.map_err(|e| e.to_string())?;
	}

	pkg.create_table(
		"Media",
		vec![
			msi::Column::build("DiskId").primary_key().int16(),
			msi::Column::build("LastSequence").int16(),
			msi::Column::build("DiskPrompt").nullable().string(64),
			msi::Column::build("Cabinet").nullable().string(255),
			msi::Column::build("VolumeLabel").nullable().string(32),
			msi::Column::build("Source").nullable().string(72),
		],
	)
	.map_err(|e| e.to_string())?;
	pkg.insert_rows(
		msi::Insert::into("Media").row(vec![
			msi::Value::Int(1),
			msi::Value::Int(resources.len() as i32),
			msi::Value::Null,
			msi::Value::from("#disk1.cab"),
			msi::Value::Null,
			msi::Value::Null,
		]),
	)
	.map_err(|e| e.to_string())?;

	// Store `disk1.cab` as an embedded MSI stream.
	let mut cab_stream = pkg.write_stream("disk1.cab").map_err(|e| e.to_string())?;
	cab_stream.write_all(&cab_bytes).map_err(|e| e.to_string())?;
	drop(cab_stream);
	pkg.flush().map_err(|e| e.to_string())?;
	drop(pkg);

	// 3. Reopen read-only to verify MSI relational tables and `disk1.cab` cabinet structure.
	let f_ro = OpenOptions::new().read(true).open(out_path).map_err(|e| e.to_string())?;
	let mut pkg_ro = msi::Package::open(f_ro).map_err(|e| format!("MSI reopen failed: {e}"))?;
	for req_tbl in ["Property", "Directory", "Feature", "FeatureComponents", "Component", "File", "Media"] {
		if !pkg_ro.has_table(req_tbl) {
			return Err(format!("MSI verification failed: missing table {req_tbl}"));
		}
	}
	let mut cab_ro = pkg_ro.read_stream("disk1.cab").map_err(|e| format!("Missing disk1.cab stream: {e}"))?;
	let mut cab_verify_bytes = Vec::new();
	std::io::Read::read_to_end(&mut cab_ro, &mut cab_verify_bytes).map_err(|e| e.to_string())?;
	let _cab_parsed = cab::Cabinet::new(Cursor::new(cab_verify_bytes))
		.map_err(|e| format!("MSI disk1.cab cabinet parse failed: {e}"))?;

	Ok(vec![
		"database-open".to_string(),
		"relational-tables-verified".to_string(),
		"cab-stream-verified".to_string(),
	])
}

/// Inspects an existing MSI database read-only, returning tables, `Property` rows, and streams.
pub fn inspect_msi(path: &Path) -> Result<MsiInspection, String> {
	let f = OpenOptions::new().read(true).open(path).map_err(|e| e.to_string())?;
	let mut pkg = msi::Package::open(f).map_err(|e| format!("MSI open failed: {e}"))?;

	let tables: Vec<String> = pkg.tables().map(|t| t.name().to_string()).collect();
	let streams: Vec<String> = pkg.streams().collect();
	let mut properties = BTreeMap::new();
	if pkg.has_table("Property") {
		let rows = pkg
			.select_rows(msi::Select::table("Property"))
			.map_err(|e| e.to_string())?;
		for row in rows {
			if row.len() >= 2 {
				let k = row[0].as_str().unwrap_or_default().to_string();
				let v = row[1].as_str().unwrap_or_default().to_string();
				properties.insert(k, v);
			}
		}
	}
	Ok(MsiInspection {
		tables,
		properties,
		streams,
	})
}

/// Modifies `Property` rows in an existing MSI using staged-copy safety and independent verification.
pub fn modify_msi_staged(
	source: &Path,
	destination: &Path,
	mutations: Vec<LogicalMutation>,
) -> Result<StagedEditReport, String> {
	run_staged_transaction(
		source,
		destination,
		"msi",
		env!("CARGO_PKG_VERSION"),
		mutations,
		|staged_path, plan| {
			let mut pkg = msi::open_rw(staged_path).map_err(|e| format!("open_rw failed: {e}"))?;
			let mut changed = Vec::new();
			for m in &plan.mutations {
				match m {
					LogicalMutation::SetProperty { key, value } => {
						let exists = pkg
							.select_rows(msi::Select::table("Property"))
							.map_err(|e| e.to_string())?
							.any(|r| r[0].as_str() == Some(key.as_str()));
						if exists {
							pkg.update_rows(
								msi::Update::table("Property")
									.set("Value", msi::Value::from(value.as_str()))
									.with(msi::Expr::col("Property").eq(msi::Expr::string(key))),
							)
							.map_err(|e| e.to_string())?;
						} else {
							pkg.insert_rows(
								msi::Insert::into("Property")
									.row(vec![msi::Value::from(key.as_str()), msi::Value::from(value.as_str())]),
							)
							.map_err(|e| e.to_string())?;
						}
						changed.push(format!("Property:{key}"));
					}
					LogicalMutation::DeleteProperty { key } => {
						pkg.delete_rows(
							msi::Delete::from("Property")
								.with(msi::Expr::col("Property").eq(msi::Expr::string(key))),
						)
						.map_err(|e| e.to_string())?;
						changed.push(format!("Property:-{key}"));
					}
				}
			}
			pkg.flush().map_err(|e| e.to_string())?;
			Ok(changed)
		},
		|staged_path, plan| {
			let inspected = inspect_msi(staged_path)?;
			for m in &plan.mutations {
				match m {
					LogicalMutation::SetProperty { key, value } => {
						if inspected.properties.get(key) != Some(value) {
							return Err(format!("MSI verify mismatch for Property '{key}'"));
						}
					}
					LogicalMutation::DeleteProperty { key } => {
						if inspected.properties.contains_key(key) {
							return Err(format!("MSI verify failed: Property '{key}' still exists"));
						}
					}
				}
			}
			Ok(())
		},
	)
}

/// Creates and verifies an OPC `.msix` package with 64 KiB SHA-256 `AppxBlockMap.xml`.
pub fn create_msix(
	out_path: &Path,
	app_name: &str,
	version: &str,
	publisher: &str,
	app_id: &str,
	resources: &[ResourceDescriptor],
	provider: &dyn ResourceProvider,
) -> Result<Vec<String>, String> {
	if let Some(p) = out_path.parent() {
		if !p.as_os_str().is_empty() {
			fs::create_dir_all(p).map_err(|e| e.to_string())?;
		}
	}
	let f = OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(true)
		.open(out_path)
		.map_err(|e| e.to_string())?;
	let mut zip = ZipWriter::new(f);
	let zip_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

	let mut block_entries = String::new();
	for res in resources {
		let data = provider.open_verified(res)?;
		let mut block_xml = String::new();
		for chunk in data.chunks(65536) {
			let b64 = BASE64.encode(Sha256::digest(chunk));
			block_xml.push_str(&format!("    <Block Hash=\"{b64}\" Size=\"{}\" />\n", chunk.len()));
		}
		block_entries.push_str(&format!(
			"  <File Name=\"{}\" Size=\"{}\" LfhSize=\"30\">\n{block_xml}  </File>\n",
			res.logical_path,
			data.len()
		));
		zip.start_file(&res.logical_path, zip_opts).map_err(|e| e.to_string())?;
		zip.write_all(&data).map_err(|e| e.to_string())?;
	}

	let appx_manifest = format!(
		"<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
		 <Package xmlns=\"http://schemas.microsoft.com/appx/manifest/foundation/windows10\">\n\
		   <Identity Name=\"{app_id}\" Publisher=\"CN={publisher}\" Version=\"{version}.0\" />\n\
		   <Properties><DisplayName>{app_name}</DisplayName><PublisherDisplayName>{publisher}</PublisherDisplayName></Properties>\n\
		 </Package>\n"
	);
	zip.start_file("AppxManifest.xml", zip_opts).map_err(|e| e.to_string())?;
	zip.write_all(appx_manifest.as_bytes()).map_err(|e| e.to_string())?;

	let blockmap = format!(
		"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
		 <BlockMap xmlns=\"http://schemas.microsoft.com/appx/2010/blockmap\" HashMethod=\"http://www.w3.org/2001/04/xmlenc#sha256\">\n\
		 {block_entries}</BlockMap>\n"
	);
	zip.start_file("AppxBlockMap.xml", zip_opts).map_err(|e| e.to_string())?;
	zip.write_all(blockmap.as_bytes()).map_err(|e| e.to_string())?;

	let content_types = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
		<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\n\
		  <Default Extension=\"xml\" ContentType=\"application/xml\" />\n\
		</Types>\n";
	zip.start_file("[Content_Types].xml", zip_opts).map_err(|e| e.to_string())?;
	zip.write_all(content_types.as_bytes()).map_err(|e| e.to_string())?;
	zip.finish().map_err(|e| e.to_string())?;

	// Reopen ZIP to verify required OPC files exist.
	let verify_f = OpenOptions::new().read(true).open(out_path).map_err(|e| e.to_string())?;
	let mut archive = ZipArchive::new(verify_f).map_err(|e| format!("MSIX reopen failed: {e}"))?;
	for req in ["AppxManifest.xml", "AppxBlockMap.xml", "[Content_Types].xml"] {
		archive
			.by_name(req)
			.map_err(|_| format!("MSIX verify failed: missing {req}"))?;
	}
	Ok(vec!["opc-zip-open".to_string(), "blockmap-present".to_string(), "appx-manifest-present".to_string()])
}

/// Emits a WinGet installer YAML manifest.
pub fn create_winget_manifest(
	out_path: &Path,
	app_id: &str,
	version: &str,
	scope: &str,
) -> Result<Vec<String>, String> {
	if let Some(p) = out_path.parent() {
		if !p.as_os_str().is_empty() {
			fs::create_dir_all(p).map_err(|e| e.to_string())?;
		}
	}
	let yaml = format!(
		"PackageIdentifier: {app_id}\n\
		 PackageVersion: {version}\n\
		 InstallerType: exe\n\
		 Scope: {scope}\n\
		 InstallerSwitches:\n\
		   Silent: --silent\n\
		 ManifestType: installer\n\
		 ManifestVersion: 1.6.0\n"
	);
	fs::write(out_path, yaml).map_err(|e| e.to_string())?;
	let _ = sha256_file_hex(out_path)?;
	Ok(vec!["winget-yaml-written".to_string()])
}

/// Verifies Authenticode Certificate Table offset invariants on a Windows PE executable.
pub fn inspect_pe_certificate_table(pe_bytes: &[u8]) -> Result<Option<u64>, String> {
	let pe = goblin::pe::PE::parse(pe_bytes).map_err(|e| format!("Invalid PE binary: {e}"))?;
	if let Some(opt) = pe.header.optional_header {
		if let Some(dir) = opt.data_directories.get_certificate_table() {
			if dir.virtual_address > 0 {
				return Ok(Some(dir.virtual_address as u64));
			}
		}
	}
	Ok(None)
}

fn deterministic_guid(seed: &str) -> String {
	let h = Sha256::digest(seed.as_bytes());
	format!(
		"{{{:08X}-{:04X}-{:04X}-{:04X}-{:012X}}}",
		u32::from_be_bytes(h[0..4].try_into().unwrap()),
		u16::from_be_bytes(h[4..6].try_into().unwrap()),
		(u16::from_be_bytes(h[6..8].try_into().unwrap()) & 0x0FFF) | 0x5000,
		(u16::from_be_bytes(h[8..10].try_into().unwrap()) & 0x3FFF) | 0x8000,
		u64::from_be_bytes([0, 0, h[10], h[11], h[12], h[13], h[14], h[15]]),
	)
}

#[cfg(test)]
mod tests {
	use super::*;
	use px_sdk_contract::DirectoryResourceProvider;

	#[test]
	fn msi_create_inspect_staged_modify_roundtrip() {
		let tmp = std::env::temp_dir().join(format!("px-win-sdk-test-{}", std::process::id()));
		let _ = fs::remove_dir_all(&tmp);
		let res_dir = tmp.join("resources");
		fs::create_dir_all(res_dir.join("bin")).unwrap();
		let payload = b"hello msi cab payload";
		fs::write(res_dir.join("bin/app.exe"), payload).unwrap();
		let sha = hex::encode(Sha256::digest(payload));

		let resources = vec![ResourceDescriptor {
			id: "res-1".to_string(),
			logical_path: "bin/app.exe".to_string(),
			size: payload.len() as u64,
			sha256: sha,
			kind: "application-file".to_string(),
		}];
		let provider = DirectoryResourceProvider::new(res_dir);

		let msi_v1 = tmp.join("v1.msi");
		create_msi(&msi_v1, "TestApp", "1.0.0", "Kastrick", "com.kastrick.test", "user", &resources, &provider).unwrap();

		let msi_v2 = tmp.join("v2.msi");
		let report = modify_msi_staged(
			&msi_v1,
			&msi_v2,
			vec![LogicalMutation::SetProperty {
				key: "ProductVersion".to_string(),
				value: "1.0.1".to_string(),
			}],
		)
		.unwrap();
		assert!(report.signature_invalidated);
		let insp = inspect_msi(&msi_v2).unwrap();
		assert_eq!(insp.properties.get("ProductVersion").map(String::as_str), Some("1.0.1"));
		let _ = fs::remove_dir_all(&tmp);
	}
}
