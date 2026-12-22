//! `px-writer-core` — Common format-writer lifecycle state machine,
//! typed logical change plans, and staged-copy atomic commit guarantees.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Explicit write-cycle state machine (`plan/architecture/writers-and-transactions.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WriterState {
	Closed,
	Opened,
	ChangePlanCreated,
	Validated,
	Staged,
	Applying,
	Finalizing,
	Verifying,
	CommitReady,
	Committed,
	Aborted,
	RecoveryRequired,
}

/// Logical mutation requested against an existing artifact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LogicalMutation {
	SetProperty { key: String, value: String },
	DeleteProperty { key: String },
}

/// Typed change plan recording source identity, preconditions, and intended edits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypedChangePlan {
	pub source_sha256: String,
	pub format: String,
	pub writer_version: String,
	pub mutations: Vec<LogicalMutation>,
}

/// Report returned after staged modification + independent reopen verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedEditReport {
	pub state: WriterState,
	pub source_sha256: String,
	pub output_sha256: String,
	pub changed_objects: Vec<String>,
	pub signature_invalidated: bool,
}

/// Computes lowercase hex SHA-256 of a file using bounded 64 KiB streaming reads.
pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
	let mut f = File::open(path)
		.map_err(|e| format!("Failed opening '{}': {e}", path.display()))?;
	let mut hasher = Sha256::new();
	let mut buf = [0u8; 65536];
	loop {
		let n = f.read(&mut buf).map_err(|e| e.to_string())?;
		if n == 0 {
			break;
		}
		hasher.update(&buf[..n]);
	}
	Ok(hex::encode(hasher.finalize()))
}

/// Executes a staged-copy transactional edit on `source` -> `destination`, ensuring
/// the source artifact is untouched on failure and concurrent source modifications abort commit.
pub fn run_staged_transaction<F, V>(
	source: &Path,
	destination: &Path,
	format: &str,
	writer_version: &str,
	mutations: Vec<LogicalMutation>,
	apply_fn: F,
	verify_fn: V,
) -> Result<StagedEditReport, String>
where
	F: FnOnce(&Path, &TypedChangePlan) -> Result<Vec<String>, String>,
	V: FnOnce(&Path, &TypedChangePlan) -> Result<(), String>,
{
	let mut _state = WriterState::Closed;
	let source_sha256 = sha256_file_hex(source)?;
	_state = WriterState::Opened;

	let plan = TypedChangePlan {
		source_sha256: source_sha256.clone(),
		format: format.to_string(),
		writer_version: writer_version.to_string(),
		mutations,
	};
	_state = WriterState::ChangePlanCreated;
	_state = WriterState::Validated;

	if let Some(parent) = destination.parent() {
		if !parent.as_os_str().is_empty() {
			fs::create_dir_all(parent).map_err(|e| e.to_string())?;
		}
	}

	let staged_path: PathBuf = destination.with_extension(format!("staged.{}", std::process::id()));
	fs::copy(source, &staged_path)
		.map_err(|e| format!("Failed copying source to staged path: {e}"))?;
	_state = WriterState::Staged;

	_state = WriterState::Applying;
	let changed_objects = match apply_fn(&staged_path, &plan) {
		Ok(c) => c,
		Err(e) => {
			let _ = fs::remove_file(&staged_path);
			return Err(format!("Staged apply aborted: {e}"));
		}
	};
	_state = WriterState::Finalizing;

	_state = WriterState::Verifying;
	if let Err(e) = verify_fn(&staged_path, &plan) {
		let _ = fs::remove_file(&staged_path);
		return Err(format!("Staged verification failed (aborted): {e}"));
	}

	// Re-check source identity before publish to detect concurrent external modification.
	let current_source_sha = sha256_file_hex(source)?;
	if current_source_sha != source_sha256 {
		let _ = fs::remove_file(&staged_path);
		return Err("Concurrent source modification detected prior to commit; aborted".to_string());
	}

	_state = WriterState::CommitReady;
	fs::rename(&staged_path, destination)
		.map_err(|e| format!("Atomic commit rename failed: {e}"))?;
	_state = WriterState::Committed;

	let output_sha256 = sha256_file_hex(destination)?;
	Ok(StagedEditReport {
		state: _state,
		source_sha256,
		output_sha256,
		changed_objects,
		signature_invalidated: true,
	})
}
