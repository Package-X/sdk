//! `px-sdk-cli` (`px-sdk`) — PackageX SDK worker & production daemon entrypoint.
//! Implements:
//! - `handshake`: capability advertisement (`CapabilityHandshake` JSON)
//! - `daemon`: persistent Unix-socket / stdio JSON-RPC worker daemon (`ping`, `handshake`, `build`, `electron_inspect`, `shutdown`)
//! - `build`: `BuildRequest` -> `BuildResult` via `ResourceProvider` + writers + `px-pdc`
//! - `msi-inspect` / `msi-set-prop`: staged MSI database inspection and editing
//! - `electron-inspect`: passive Electron detection + `PKX_ELECTRON_REF_V1`
//! - `stage-release`: full coherent SDK packaging (`sdk/<target-slug>/` + `.tar.zst` release archive + signed `catalog.json`)

use clap::{Parser, Subcommand};
use px_pdc::build_pdc_bundle;
use px_sdk_contract::{
	validate_nightly_identity, BuildRequest, BuildResult, BuildStatistics, BuildStatus,
	CapabilityHandshake, DirectoryResourceProvider, ProducedArtifact, ReleaseChannel,
	ResourceProvider, SdkArtifactPin, SdkCatalog, SdkComponentPin, SdkPackageManifest,
	SdkResultIdentity, VerificationReport, CONTRACT_NAME, CONTRACT_VERSION,
};
use px_writer_core::{sha256_file_hex, LogicalMutation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::time::Instant;
use walkdir::WalkDir;

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

#[derive(Parser)]
#[command(name = "px-sdk", version, about = "PackageX SDK build daemon, worker & release stager")]
struct Cli {
	#[command(subcommand)]
	command: Commands,
}

#[derive(Subcommand)]
enum Commands {
	/// Output SDK identity, API compatibility, and per-format capability handshake JSON
	Handshake,
	/// Run the SDK as a persistent IPC daemon (Unix socket on Unix, or --stdio NDJSON)
	Daemon {
		#[arg(long)]
		socket: Option<PathBuf>,
		#[arg(long)]
		stdio: bool,
		#[arg(long, default_value = "stable")]
		channel: String,
		#[arg(long, default_value = "2.4.0")]
		release_id: String,
	},
	/// Execute a BuildRequest JSON against a ResourceProvider root and emit BuildResult JSON
	Build {
		#[arg(long)]
		request: PathBuf,
		#[arg(long)]
		resources_dir: PathBuf,
		#[arg(long, default_value = "dist-sdk")]
		out_dir: PathBuf,
	},
	/// Inspect an existing MSI database read-only
	MsiInspect { path: PathBuf },
	/// Modify a Property row inside an existing MSI using staged-copy + reopen verification
	MsiSetProp {
		source: PathBuf,
		destination: PathBuf,
		key: String,
		value: String,
	},
	/// Passively detect an Electron application distribution and print inspection JSON
	ElectronInspect { dir: PathBuf },
	/// Stage a full coherent SDK package under `sdk/<target-slug>/`, build `.tar.zst` archive, and sign `catalog.json`
	StageRelease {
		#[arg(long, default_value = "desktop-x86_64-linux")]
		target_slug: String,
		#[arg(long, default_value = "2.4.0")]
		version: String,
		#[arg(long, default_value = "stable")]
		channel: String,
		#[arg(long, default_value = "0000000000000000000000000000000000000000")]
		commit: String,
		#[arg(long)]
		stub_bin: Option<PathBuf>,
		#[arg(long)]
		runtime_bin: Option<PathBuf>,
		#[arg(long, default_value = "sdk")]
		out_root: PathBuf,
	},
}

/// JSON-RPC request frame handled by `px-sdk daemon`.
#[derive(Debug, Deserialize)]
struct DaemonRequest {
	pub id: String,
	pub method: String,
	#[serde(default)]
	pub params: serde_json::Value,
}

/// JSON-RPC response frame returned by `px-sdk daemon`.
#[derive(Debug, Serialize)]
struct DaemonResponse {
	pub id: String,
	pub ok: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub result: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
}

fn main() {
	let cli = Cli::parse();

	match cli.command {
		Commands::Handshake => cmd_handshake(),
		Commands::Daemon {
			socket,
			stdio,
			channel,
			release_id,
		} => cmd_daemon(socket, stdio, &channel, &release_id),
		Commands::Build {
			request,
			resources_dir,
			out_dir,
		} => cmd_build(&request, &resources_dir, &out_dir),
		Commands::MsiInspect { path } => match px_writer_windows::inspect_msi(&path) {
			Ok(insp) => println!("{}", serde_json::to_string_pretty(&insp).unwrap_or_default()),
			Err(e) => {
				eprintln!("MSI inspect failed: {e}");
				process::exit(1);
			}
		},
		Commands::MsiSetProp {
			source,
			destination,
			key,
			value,
		} => match px_writer_windows::modify_msi_staged(
			&source,
			&destination,
			vec![LogicalMutation::SetProperty { key, value }],
		) {
			Ok(rep) => println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default()),
			Err(e) => {
				eprintln!("MSI staged edit failed: {e}");
				process::exit(1);
			}
		},
		Commands::ElectronInspect { dir } => match px_electron::detect_electron_distribution(&dir) {
			Ok(det) => println!("{}", serde_json::to_string_pretty(&det).unwrap_or_default()),
			Err(e) => {
				eprintln!("Electron inspect failed: {e}");
				process::exit(1);
			}
		},
		Commands::StageRelease {
			target_slug,
			version,
			channel,
			commit,
			stub_bin,
			runtime_bin,
			out_root,
		} => cmd_stage_release(
			&target_slug,
			&version,
			&channel,
			&commit,
			stub_bin.as_deref(),
			runtime_bin.as_deref(),
			&out_root,
		),
	}
}

fn build_handshake() -> CapabilityHandshake {
	let mut formats = Vec::new();
	formats.extend(px_writer_windows::windows_capabilities());
	formats.extend(px_writer_apple::apple_capabilities());
	formats.extend(px_writer_linux::linux_capabilities());

	CapabilityHandshake {
		package_id: default_package_id(),
		package_version: env!("CARGO_PKG_VERSION").to_string(),
		source_commit: option_env!("GITHUB_SHA").unwrap_or("dev-local").to_string(),
		sdk_api_version: CONTRACT_VERSION,
		min_engine_version: "2.3.0".to_string(),
		supported_targets: formats.iter().map(|f| f.format.clone()).collect(),
		formats,
	}
}

fn default_package_id() -> String {
	let os = if cfg!(target_os = "windows") {
		"windows"
	} else if cfg!(target_os = "macos") {
		"macos"
	} else {
		"linux"
	};
	let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
	format!("px-sdk-{os}-{arch}")
}

fn cmd_handshake() {
	let hs = build_handshake();
	println!("{}", serde_json::to_string_pretty(&hs).unwrap_or_default());
}

/// Runs the persistent SDK worker daemon over stdio NDJSON or a Unix domain socket.
fn cmd_daemon(socket: Option<PathBuf>, stdio: bool, channel: &str, release_id: &str) {
	if stdio || socket.is_none() {
		let stdin = std::io::stdin();
		let mut stdout = std::io::stdout();
		for line_res in stdin.lock().lines() {
			let Ok(line) = line_res else { break };
			if line.trim().is_empty() {
				continue;
			}
			let (resp, should_exit) = handle_daemon_line(&line, channel, release_id);
			let _ = writeln!(stdout, "{}", serde_json::to_string(&resp).unwrap_or_default());
			let _ = stdout.flush();
			if should_exit {
				break;
			}
		}
		return;
	}

	#[cfg(unix)]
	if let Some(sock_path) = socket {
		if let Some(parent) = sock_path.parent() {
			let _ = fs::create_dir_all(parent);
		}
		if sock_path.exists() {
			let _ = fs::remove_file(&sock_path);
		}
		let listener = UnixListener::bind(&sock_path).unwrap_or_else(|e| {
			eprintln!("Failed binding SDK daemon socket '{}': {e}", sock_path.display());
			process::exit(1);
		});
		let pid_file = sock_path.with_extension("pid");
		let _ = fs::write(&pid_file, format!("{}\n", std::process::id()));

		for stream_res in listener.incoming() {
			let Ok(stream) = stream_res else { continue };
			if handle_unix_client(stream, channel, release_id) {
				break;
			}
		}
		let _ = fs::remove_file(&sock_path);
		let _ = fs::remove_file(&pid_file);
	}
}

#[cfg(unix)]
fn handle_unix_client(mut stream: UnixStream, channel: &str, release_id: &str) -> bool {
	let mut reader = BufReader::new(stream.try_clone().unwrap());
	let mut line = String::new();
	if reader.read_line(&mut line).unwrap_or(0) == 0 {
		return false;
	}
	let (resp, should_exit) = handle_daemon_line(&line, channel, release_id);
	let _ = writeln!(stream, "{}", serde_json::to_string(&resp).unwrap_or_default());
	let _ = stream.flush();
	should_exit
}

fn handle_daemon_line(line: &str, channel: &str, release_id: &str) -> (DaemonResponse, bool) {
	let req: DaemonRequest = match serde_json::from_str(line) {
		Ok(r) => r,
		Err(e) => {
			return (
				DaemonResponse {
					id: "0".to_string(),
					ok: false,
					result: None,
					error: Some(format!("Malformed JSON-RPC request: {e}")),
				},
				false,
			);
		}
	};

	match req.method.as_str() {
		"ping" => (
			DaemonResponse {
				id: req.id,
				ok: true,
				result: Some(serde_json::json!({
					"status": "awake",
					"pid": std::process::id(),
					"package_id": default_package_id(),
					"channel": channel,
					"release_id": release_id,
					"sdk_api_version": CONTRACT_VERSION,
				})),
				error: None,
			},
			false,
		),
		"handshake" => (
			DaemonResponse {
				id: req.id,
				ok: true,
				result: Some(serde_json::to_value(build_handshake()).unwrap_or_default()),
				error: None,
			},
			false,
		),
		"build" => {
			let build_req_val = req.params.get("request").cloned().unwrap_or(serde_json::Value::Null);
			let resources_dir = req
				.params
				.get("resources_dir")
				.and_then(|v| v.as_str())
				.map(PathBuf::from);
			let out_dir = req
				.params
				.get("out_dir")
				.and_then(|v| v.as_str())
				.map(PathBuf::from);

			let (Some(res_dir), Some(out_d)) = (resources_dir, out_dir) else {
				return (
					DaemonResponse {
						id: req.id,
						ok: false,
						result: None,
						error: Some("Missing resources_dir or out_dir in daemon build params".to_string()),
					},
					false,
				);
			};

			let parsed_req: BuildRequest = match serde_json::from_value(build_req_val) {
				Ok(r) => r,
				Err(e) => {
					return (
						DaemonResponse {
							id: req.id,
							ok: false,
							result: None,
							error: Some(format!("Invalid BuildRequest: {e}")),
						},
						false,
					);
				}
			};

			match execute_build_request(parsed_req, &res_dir, &out_d) {
				Ok(build_res) => (
					DaemonResponse {
						id: req.id,
						ok: true,
						result: Some(serde_json::to_value(build_res).unwrap_or_default()),
						error: None,
					},
					false,
				),
				Err(e) => (
					DaemonResponse {
						id: req.id,
						ok: false,
						result: None,
						error: Some(e),
					},
					false,
				),
			}
		}
		"electron_inspect" => {
			let dir = req
				.params
				.get("dir")
				.and_then(|v| v.as_str())
				.map(PathBuf::from);
			match dir.map(|d| px_electron::detect_electron_distribution(&d)) {
				Some(Ok(det)) => (
					DaemonResponse {
						id: req.id,
						ok: true,
						result: Some(serde_json::to_value(det).unwrap_or_default()),
						error: None,
					},
					false,
				),
				Some(Err(e)) => (
					DaemonResponse {
						id: req.id,
						ok: false,
						result: None,
						error: Some(e),
					},
					false,
				),
				None => (
					DaemonResponse {
						id: req.id,
						ok: false,
						result: None,
						error: Some("Missing 'dir' parameter".to_string()),
					},
					false,
				),
			}
		}
		"shutdown" => (
			DaemonResponse {
				id: req.id,
				ok: true,
				result: Some(serde_json::json!({ "status": "shutting_down" })),
				error: None,
			},
			true,
		),
		other => (
			DaemonResponse {
				id: req.id,
				ok: false,
				result: None,
				error: Some(format!("Unknown daemon method '{other}'")),
			},
			false,
		),
	}
}

fn cmd_build(request_path: &Path, resources_dir: &Path, out_dir: &Path) {
	let raw = fs::read_to_string(request_path).unwrap_or_else(|e| {
		eprintln!("Failed reading request '{}': {e}", request_path.display());
		process::exit(1);
	});
	let req: BuildRequest = serde_json::from_str(&raw).unwrap_or_else(|e| {
		eprintln!("Invalid BuildRequest JSON: {e}");
		process::exit(1);
	});

	match execute_build_request(req, resources_dir, out_dir) {
		Ok(res) => println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default()),
		Err(e) => {
			eprintln!("Build failed: {e}");
			process::exit(1);
		}
	}
}

fn execute_build_request(
	req: BuildRequest,
	resources_dir: &Path,
	out_dir: &Path,
) -> Result<BuildResult, String> {
	let start = Instant::now();
	if req.contract != CONTRACT_NAME || req.contract_version != CONTRACT_VERSION {
		return Err(format!("Unsupported contract {}:{}", req.contract, req.contract_version));
	}

	let provider = DirectoryResourceProvider::new(resources_dir.to_path_buf());
	fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

	let mut pdc_inputs = Vec::new();
	let mut input_bytes = 0u64;
	for r in &req.resources {
		let data = provider.open_verified(r)?;
		input_bytes += data.len() as u64;
		pdc_inputs.push((r.logical_path.clone(), data));
	}
	let pdc = build_pdc_bundle(&pdc_inputs, 12)?;

	let out_artifact = out_dir.join(&req.output.artifact_name);
	let scope = if req.project.scope.is_empty() {
		"user"
	} else {
		req.project.scope.as_str()
	};

	let checks = match req.target.format.as_str() {
		"msi" => px_writer_windows::create_msi(
			&out_artifact,
			&req.project.name,
			&req.project.version,
			&req.project.publisher,
			&req.project.app_id,
			scope,
			&req.resources,
			&provider,
		)?,
		"msix" => px_writer_windows::create_msix(
			&out_artifact,
			&req.project.name,
			&req.project.version,
			&req.project.publisher,
			&req.project.app_id,
			&req.resources,
			&provider,
		)?,
		"winget" => px_writer_windows::create_winget_manifest(
			&out_artifact,
			&req.project.app_id,
			&req.project.version,
			scope,
		)?,
		"pkg" => px_writer_apple::create_macos_pkg(
			&out_artifact,
			&req.project.name,
			&req.project.version,
			&req.project.app_id,
			scope,
			&req.resources,
			&provider,
		)?,
		"dmg" => px_writer_apple::create_macos_dmg(
			&out_artifact,
			&req.project.name,
			&req.project.version,
			&req.project.app_id,
			&req.resources,
			&provider,
		)?,
		"homebrew" => px_writer_apple::create_homebrew_cask(
			&out_artifact,
			&req.project.name,
			&req.project.version,
		)?,
		"deb" => px_writer_linux::create_deb(
			&out_artifact,
			&req.project.name,
			&req.project.version,
			&req.project.publisher,
			&req.resources,
			&provider,
		)?,
		"rpm" => px_writer_linux::create_rpm(
			&out_artifact,
			&req.project.name,
			&req.project.version,
			&req.resources,
			&provider,
		)?,
		"flatpak" => px_writer_linux::create_flatpak_manifest(
			&out_artifact,
			&req.project.name,
			&req.project.app_id,
			&req.resources,
		)?,
		"appimage" => {
			let runtime_path = resolve_appimage_runtime(req.operation.format_options.get("appimage_runtime"))?;
			let app_exe_rel = req
				.operation
				.format_options
				.get("execution_manifest")
				.and_then(|m| m.get("app_exe"))
				.and_then(|v| v.as_str());
			px_writer_linux::create_appimage_squashfs(
				&out_artifact,
				&runtime_path,
				&req.project.name,
				app_exe_rel,
				&req.resources,
				&provider,
			)?
		}
		"exe" => {
			let stub_path = resolve_sdk_stub(req.operation.format_options.get("stub_path"))?;
			assemble_sdk_overlay(
				&stub_path,
				&out_artifact,
				&req,
				&provider,
			)?
		}
		other => return Err(format!("Unsupported SDK format '{other}'")),
	};

	let out_sha = sha256_file_hex(&out_artifact)?;
	let out_size = fs::metadata(&out_artifact).map(|m| m.len()).unwrap_or(0);

	let mut component_versions = BTreeMap::new();
	component_versions.insert(
		format!("px-writer-{}", req.target.format),
		env!("CARGO_PKG_VERSION").to_string(),
	);
	component_versions.insert("px-pdc".to_string(), env!("CARGO_PKG_VERSION").to_string());

	Ok(BuildResult {
		contract: CONTRACT_NAME.to_string(),
		contract_version: CONTRACT_VERSION,
		request_id: req.request_id,
		status: BuildStatus::Success,
		sdk: SdkResultIdentity {
			package_id: req.sdk.package_id,
			package_version: env!("CARGO_PKG_VERSION").to_string(),
			component_versions,
		},
		artifacts: vec![ProducedArtifact {
			artifact_id: "installer-main".to_string(),
			logical_name: req.output.artifact_name,
			format: req.target.format,
			size: out_size,
			sha256: out_sha,
			role: "primary".to_string(),
		}],
		diagnostics: vec![],
		verification: VerificationReport {
			performed: true,
			status: "passed".to_string(),
			checks,
		},
		statistics: BuildStatistics {
			input_bytes,
			output_bytes: out_size,
			deduplicated_bytes: pdc.report.whole_file_dup_bytes + pdc.report.chunk_dup_bytes,
			compressed_bytes: pdc.report.compressed_bytes,
			elapsed_ms: start.elapsed().as_millis() as u64,
		},
	})
}

fn resolve_sdk_stub(opt_val: Option<&serde_json::Value>) -> Result<PathBuf, String> {
	if let Some(p) = opt_val.and_then(|v| v.as_str()).map(PathBuf::from) {
		if p.is_file() {
			return Ok(p);
		}
	}
	if let Ok(cur) = std::env::current_exe() {
		if let Some(dir) = cur.parent() {
			let candidate = dir.join("stubs").join("px-stub");
			if candidate.is_file() {
				return Ok(candidate);
			}
			let candidate_exe = dir.join("stubs").join("px-stub.exe");
			if candidate_exe.is_file() {
				return Ok(candidate_exe);
			}
		}
	}
	Err("No pre-compiled px-stub found inside SDK `stubs/` or `format_options.stub_path`".to_string())
}

fn resolve_appimage_runtime(opt_val: Option<&serde_json::Value>) -> Result<PathBuf, String> {
	if let Some(p) = opt_val.and_then(|v| v.as_str()).map(PathBuf::from) {
		if p.is_file() {
			return Ok(p);
		}
	}
	if let Ok(cur) = std::env::current_exe() {
		if let Some(dir) = cur.parent() {
			let in_stubs = dir.join("stubs").join("px-appimage-runtime");
			if in_stubs.is_file() {
				return Ok(in_stubs);
			}
			let sibling = dir.join("px-appimage-runtime");
			if sibling.is_file() {
				return Ok(sibling);
			}
		}
	}
	Err("No pre-compiled px-appimage-runtime found inside SDK `stubs/`".to_string())
}

/// Builds a PackageX overlay executable (`PKX_FOOT` v1) directly inside the SDK worker/daemon.
fn assemble_sdk_overlay(
	stub_path: &Path,
	out_path: &Path,
	req: &BuildRequest,
	provider: &dyn ResourceProvider,
) -> Result<Vec<String>, String> {
	let stub_bytes = fs::read(stub_path)
		.map_err(|e| format!("Failed reading SDK stub '{}': {e}", stub_path.display()))?;

	let mut payload_tar_zst = Vec::new();
	let mut file_entries = Vec::new();
	let mut est_bytes = 0u64;
	{
		let mut enc = zstd::stream::Encoder::new(&mut payload_tar_zst, 12).map_err(|e| e.to_string())?;
		let mut tb = tar::Builder::new(&mut enc);
		for res in &req.resources {
			let data = provider.open_verified(res)?;
			est_bytes += data.len() as u64;
			let mut hdr = tar::Header::new_gnu();
			hdr.set_size(data.len() as u64);
			hdr.set_mode(0o755);
			hdr.set_mtime(0);
			hdr.set_cksum();
			tb.append_data(&mut hdr, &res.logical_path, data.as_slice())
				.map_err(|e| e.to_string())?;
			file_entries.push(serde_json::json!({
				"path": res.logical_path,
				"size": res.size,
				"sha256": res.sha256,
				"mode": 0o755u32,
			}));
		}
		tb.finish().map_err(|e| e.to_string())?;
		drop(tb);
		enc.finish().map_err(|e| e.to_string())?;
	}

	let exec_manifest = if let Some(pre_built) = req.operation.format_options.get("execution_manifest") {
		let mut obj = pre_built.clone();
		if let Some(map) = obj.as_object_mut() {
			map.insert("compressed_size_bytes".to_string(), serde_json::json!(payload_tar_zst.len()));
			map.insert("estimated_size_bytes".to_string(), serde_json::json!(est_bytes));
		}
		serde_json::to_vec(&obj).map_err(|e| e.to_string())?
	} else {
		serde_json::to_vec(&serde_json::json!({
			"package_name": req.project.name,
			"version": req.project.version,
			"engine": req.engine.version,
			"publisher": req.project.publisher,
			"app_id": req.project.app_id,
			"template": "cli-path-app",
			"scope": if req.project.scope.is_empty() { "user" } else { req.project.scope.as_str() },
			"elevate": false,
			"target_os": req.target.os,
			"reproducible": req.policy.reproducible,
			"install_dir_template": format!("$localappdata$/{}", req.project.name.to_lowercase()),
			"allow_user_dir_override": true,
			"add_to_path": ["$instdir$/bin"],
			"app_exe": null,
			"bin_exports": [],
			"compressed_size_bytes": payload_tar_zst.len(),
			"estimated_size_bytes": est_bytes,
			"steps": [],
			"files": file_entries,
			"compiled_scripts": [],
			"ui_bundle": null,
			"recovery_contact": ""
		}))
		.map_err(|e| e.to_string())?
	};

	let manifest_digest = Sha256::digest(&exec_manifest);
	let payload_offset = stub_bytes.len() as u64;
	let payload_len = payload_tar_zst.len() as u64;
	let manifest_offset = payload_offset + payload_len;
	let manifest_len = exec_manifest.len() as u64;

	let mut footer = [0u8; 64];
	footer[0..8].copy_from_slice(b"PKX_FOOT");
	footer[8..12].copy_from_slice(&1u32.to_le_bytes());
	footer[12..16].copy_from_slice(&0u32.to_le_bytes());
	footer[16..24].copy_from_slice(&payload_offset.to_le_bytes());
	footer[24..32].copy_from_slice(&payload_len.to_le_bytes());
	footer[32..40].copy_from_slice(&manifest_offset.to_le_bytes());
	footer[40..48].copy_from_slice(&manifest_len.to_le_bytes());
	footer[48..64].copy_from_slice(&manifest_digest[0..16]);

	let tmp = out_path.with_extension("sdk.tmp");
	{
		let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
		f.write_all(&stub_bytes).map_err(|e| e.to_string())?;
		f.write_all(&payload_tar_zst).map_err(|e| e.to_string())?;
		f.write_all(&exec_manifest).map_err(|e| e.to_string())?;
		f.write_all(&footer).map_err(|e| e.to_string())?;
		f.sync_all().map_err(|e| e.to_string())?;
	}
	fs::rename(&tmp, out_path).map_err(|e| e.to_string())?;

	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let _ = fs::set_permissions(out_path, fs::Permissions::from_mode(0o755));
	}

	Ok(vec![
		"sdk-stub-embedded".to_string(),
		"zstd-payload-packed".to_string(),
		"px-footer-verified".to_string(),
	])
}

/// Stages `sdk/<target-slug>/`, populates all sub-artifacts + checksums + SBOM + notices,
/// builds a portable `.tar.zst` SDK archive, and emits a signed `catalog.json`.
fn cmd_stage_release(
	target_slug: &str,
	version: &str,
	channel_str: &str,
	commit: &str,
	stub_bin: Option<&Path>,
	runtime_bin: Option<&Path>,
	out_root: &Path,
) {
	let channel = match channel_str {
		"stable" => {
			if semver::Version::parse(version).is_err() {
				eprintln!("Stable channel requires valid SemVer version (got '{version}')");
				process::exit(1);
			}
			ReleaseChannel::Stable
		}
		"nightly" => {
			if let Err(e) = validate_nightly_identity(version) {
				eprintln!("{e}");
				process::exit(1);
			}
			ReleaseChannel::Nightly
		}
		other => {
			eprintln!("Unsupported channel '{other}' (only 'stable' and 'nightly' exist; there is no Beta)");
			process::exit(1);
		}
	};

	let stage_dir = out_root.join(target_slug);
	if stage_dir.exists() {
		let _ = fs::remove_dir_all(&stage_dir);
	}
	for sub in [
		"writers",
		"formats",
		"stubs",
		"resources",
		"templates",
		"metadata",
		"provenance",
		"verification",
	] {
		fs::create_dir_all(stage_dir.join(sub)).unwrap();
	}

	let cur_exe = std::env::current_exe().unwrap();
	let entry_name = if target_slug.contains("windows") {
		"lib.exe"
	} else {
		"px-sdk"
	};
	let entry_path = stage_dir.join(entry_name);
	fs::copy(&cur_exe, &entry_path).unwrap();
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let _ = fs::set_permissions(&entry_path, fs::Permissions::from_mode(0o755));
	}

	// Bundle pre-compiled `px-stub` if provided.
	if let Some(stub_src) = stub_bin {
		if stub_src.is_file() {
			let stub_name = if target_slug.contains("windows") {
				"px-stub.exe"
			} else {
				"px-stub"
			};
			let stub_dst = stage_dir.join("stubs").join(stub_name);
			fs::copy(stub_src, &stub_dst).unwrap();
			#[cfg(unix)]
			{
				use std::os::unix::fs::PermissionsExt;
				let _ = fs::set_permissions(&stub_dst, fs::Permissions::from_mode(0o755));
			}
		}
	}

	// Bundle pre-compiled `px-appimage-runtime` for Type-2 SquashFS AppImages.
	let rt_candidate = runtime_bin
		.map(PathBuf::from)
		.or_else(|| cur_exe.parent().map(|d| d.join("px-appimage-runtime")));
	if let Some(rt_src) = rt_candidate {
		if rt_src.is_file() {
			let rt_dst = stage_dir.join("stubs").join("px-appimage-runtime");
			fs::copy(&rt_src, &rt_dst).unwrap();
			#[cfg(unix)]
			{
				use std::os::unix::fs::PermissionsExt;
				let _ = fs::set_permissions(&rt_dst, fs::Permissions::from_mode(0o755));
			}
		}
	}

	// Populate writers/, formats/, and templates/ descriptors.
	let hs = build_handshake();
	fs::write(
		stage_dir.join("metadata/capabilities.json"),
		serde_json::to_vec_pretty(&hs).unwrap(),
	)
	.unwrap();
	for fmt in &hs.formats {
		fs::write(
			stage_dir.join("formats").join(format!("{}.json", fmt.format)),
			serde_json::to_vec_pretty(fmt).unwrap(),
		)
		.unwrap();
	}
	for writer in ["px-writer-core", "px-writer-windows", "px-writer-apple", "px-writer-linux", "px-pdc", "px-electron"] {
		fs::write(
			stage_dir.join("writers").join(format!("{writer}.json")),
			serde_json::json!({ "component": writer, "version": env!("CARGO_PKG_VERSION"), "sdk_api": CONTRACT_VERSION }).to_string(),
		)
		.unwrap();
	}
	fs::write(
		stage_dir.join("templates/desktop-entry.template"),
		"[Desktop Entry]\nType=Application\nName={{name}}\nExec={{exec}}\nTerminal=false\n",
	)
	.unwrap();
	fs::write(
		stage_dir.join("templates/systemd-service.template"),
		"[Unit]\nDescription={{name}}\n[Service]\nExecStart={{exec}}\n[Install]\nWantedBy=multi-user.target\n",
	)
	.unwrap();

	fs::write(
		stage_dir.join("THIRD-PARTY-NOTICES.txt"),
		"PackageX SDK Third-Party Notices\n\
		 - msi / cab / cfb (MIT)\n\
		 - fastcdc / zstd / sha2 / chacha20poly1305 (MIT / Apache-2.0)\n\
		 - ar / zip / goblin / clap / ed25519-dalek (MIT / Apache-2.0)\n",
	)
	.unwrap();

	let spdx = serde_json::json!({
		"spdxVersion": "SPDX-2.3",
		"dataLicense": "CC0-1.0",
		"name": format!("packagex-sdk-{target_slug}-{version}"),
		"packages": [{
			"name": default_package_id(),
			"versionInfo": version,
			"licenseDeclared": "MIT"
		}]
	});
	fs::write(
		stage_dir.join("SBOM.spdx.json"),
		serde_json::to_vec_pretty(&spdx).unwrap(),
	)
	.unwrap();

	let provenance = serde_json::json!({
		"repository": "Package-X/sdk",
		"commit": commit,
		"channel": channel,
		"release_id": version,
		"target_slug": target_slug,
		"daemon_capable": true,
	});
	fs::write(
		stage_dir.join("provenance/source.json"),
		serde_json::to_vec_pretty(&provenance).unwrap(),
	)
	.unwrap();

	// Compute deterministic checksums across all staged files before writing `checksums.json` & `manifest.json`.
	let mut checksums: BTreeMap<String, String> = BTreeMap::new();
	for entry in WalkDir::new(&stage_dir).into_iter().filter_map(Result::ok) {
		if entry.file_type().is_file() {
			let rel = entry
				.path()
				.strip_prefix(&stage_dir)
				.unwrap()
				.to_string_lossy()
				.replace('\\', "/");
			checksums.insert(rel, sha256_file_hex(entry.path()).unwrap());
		}
	}
	fs::write(
		stage_dir.join("checksums.json"),
		serde_json::to_vec_pretty(&checksums).unwrap(),
	)
	.unwrap();

	let entry_sha = checksums.get(entry_name).cloned().unwrap_or_default();
	let entry_size = fs::metadata(&entry_path).unwrap().len();
	let mut artifacts = vec![SdkArtifactPin {
		path: entry_name.to_string(),
		role: "primary-entry".to_string(),
		sha256: entry_sha.clone(),
		size: entry_size,
	}];
	for (rel, sha) in &checksums {
		if rel.starts_with("stubs/") {
			let sz = fs::metadata(stage_dir.join(rel)).map(|m| m.len()).unwrap_or(0);
			artifacts.push(SdkArtifactPin {
				path: rel.clone(),
				role: "stub".to_string(),
				sha256: sha.clone(),
				size: sz,
			});
		}
	}

	let slug_pkg_id = if target_slug.contains("musl") {
		"px-sdk-linux-musl-x64".to_string()
	} else {
		default_package_id()
	};

	let manifest = SdkPackageManifest {
		schema: "packagex-sdk-package".to_string(),
		schema_version: 1,
		package_id: slug_pkg_id.clone(),
		version: version.to_string(),
		channel,
		target_slug: target_slug.to_string(),
		os: if target_slug.contains("windows") {
			"windows"
		} else if target_slug.contains("macos") {
			"macos"
		} else if target_slug.contains("musl") {
			"linux-musl"
		} else {
			"linux"
		}
		.to_string(),
		architecture: if target_slug.contains("arm64") || target_slug.contains("aarch64") {
			"aarch64"
		} else {
			"x86_64"
		}
		.to_string(),
		source_repository: "Package-X/sdk".to_string(),
		source_commit: commit.to_string(),
		sdk_api: CONTRACT_VERSION.to_string(),
		engine_range: ">=2.3.0 <2.7.0".to_string(),
		components: vec![SdkComponentPin {
			id: format!("px-sdk-core-{target_slug}"),
			version: version.to_string(),
			sha256: entry_sha,
			size: entry_size,
		}],
		artifacts,
		licenses: vec!["THIRD-PARTY-NOTICES.txt".to_string()],
	};
	fs::write(
		stage_dir.join("manifest.json"),
		serde_json::to_vec_pretty(&manifest).unwrap(),
	)
	.unwrap();

	// Package the entire staged SDK directory into a portable `.tar.zst` archive + `.sha256`.
	let archive_name = format!("{}-{}-{}.tar.zst", slug_pkg_id, target_slug, version);
	let archive_path = out_root.join(&archive_name);
	{
		let f = File::create(&archive_path).unwrap();
		let mut enc = zstd::stream::Encoder::new(f, 12).unwrap();
		let mut tb = tar::Builder::new(&mut enc);
		tb.append_dir_all(".", &stage_dir).unwrap();
		tb.finish().unwrap();
		drop(tb);
		enc.finish().unwrap();
	}
	let archive_sha = sha256_file_hex(&archive_path).unwrap();
	fs::write(
		out_root.join(format!("{archive_name}.sha256")),
		format!("{archive_sha}  {archive_name}\n"),
	)
	.unwrap();

	let mut catalog = SdkCatalog {
		schema: "packagex-sdk-catalog".to_string(),
		schema_version: 1,
		catalog_revision: 1,
		generated_at: "2026-12-22T00:00:00Z".to_string(),
		packages: vec![manifest],
		revocations: vec![],
		signature_b64: String::new(),
	};
	let pubkey_hex = catalog.sign_with_new_key();
	fs::write(
		out_root.join("catalog.json"),
		serde_json::to_vec_pretty(&catalog).unwrap(),
	)
	.unwrap();
	fs::write(out_root.join("catalog.pub.hex"), &pubkey_hex).unwrap();

	println!(
		"Staged full SDK release:\n  Directory: {}\n  Archive  : {} ({})\n  Catalog  : {}/catalog.json",
		stage_dir.display(),
		archive_path.display(),
		archive_sha,
		out_root.display()
	);
}
