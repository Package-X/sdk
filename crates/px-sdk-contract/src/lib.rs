//! `px-sdk-contract` — Versioned Engine ↔ SDK Build Contract (`packagex-sdk-build` v1),
//! capability handshake, read-only `ResourceProvider`, and signed `SdkCatalog`
//! supporting only `stable` and `nightly.<8hex>` channels.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const CONTRACT_NAME: &str = "packagex-sdk-build";
pub const CONTRACT_VERSION: u32 = 1;

/// Allowed SDK release channels (Stable and Nightly only; no Beta).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseChannel {
	Stable,
	Nightly,
}

/// Validates a visible Nightly identity (`nightly.<8hex>`).
pub fn validate_nightly_identity(id: &str) -> Result<String, String> {
	let hex_part = id
		.strip_prefix("nightly.")
		.ok_or_else(|| format!("Nightly identity '{id}' must start with 'nightly.'"))?;
	if hex_part.len() != 8 || !hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
		return Err(format!(
			"Nightly identity '{id}' must have an exact 8-character hex commit prefix"
		));
	}
	Ok(hex_part.to_lowercase())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineIdentity {
	pub version: String,
	pub build_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkIdentityRef {
	pub package_id: String,
	pub package_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetDescriptor {
	pub os: String,
	pub architecture: String,
	pub format: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectIdentity {
	pub app_id: String,
	pub version: String,
	pub manifest_sha256: String,
	#[serde(default)]
	pub name: String,
	#[serde(default)]
	pub publisher: String,
	#[serde(default)]
	pub scope: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildPolicy {
	pub reproducible: bool,
	pub offline: bool,
	pub verify_after_write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceDescriptor {
	pub id: String,
	pub logical_path: String,
	pub size: u64,
	pub sha256: String,
	pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationSpec {
	pub kind: String,
	#[serde(default)]
	pub format_options: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputTarget {
	pub artifact_name: String,
	pub staging_id: String,
	#[serde(default)]
	pub destination_dir: Option<String>,
}

/// Versioned Engine -> SDK `BuildRequest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildRequest {
	pub contract: String,
	pub contract_version: u32,
	pub request_id: String,
	pub engine: EngineIdentity,
	pub sdk: SdkIdentityRef,
	pub target: TargetDescriptor,
	pub project: ProjectIdentity,
	pub policy: BuildPolicy,
	pub resources: Vec<ResourceDescriptor>,
	pub operation: OperationSpec,
	pub output: OutputTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildStatus {
	Success,
	SuccessWithWarnings,
	Unsupported,
	InvalidRequest,
	Failed,
	Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkResultIdentity {
	pub package_id: String,
	pub package_version: String,
	pub component_versions: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProducedArtifact {
	pub artifact_id: String,
	pub logical_name: String,
	pub format: String,
	pub size: u64,
	pub sha256: String,
	pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostic {
	pub code: String,
	pub severity: String,
	pub stage: String,
	pub summary: String,
	#[serde(default)]
	pub guidance: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationReport {
	pub performed: bool,
	pub status: String,
	pub checks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildStatistics {
	pub input_bytes: u64,
	pub output_bytes: u64,
	pub deduplicated_bytes: u64,
	pub compressed_bytes: u64,
	pub elapsed_ms: u64,
}

/// Versioned SDK -> Engine `BuildResult`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildResult {
	pub contract: String,
	pub contract_version: u32,
	pub request_id: String,
	pub status: BuildStatus,
	pub sdk: SdkResultIdentity,
	pub artifacts: Vec<ProducedArtifact>,
	pub diagnostics: Vec<Diagnostic>,
	pub verification: VerificationReport,
	pub statistics: BuildStatistics,
}

/// Capability declaration for a single installer output format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatCapability {
	pub format: String,
	pub operations: Vec<String>,
	pub supported_scopes: Vec<String>,
	pub supports_embedded_helper: bool,
	pub supports_electron_app_only: bool,
	pub host_restrictions: Vec<String>,
	pub notes: String,
}

/// SDK capability handshake returned to the Engine prior to running a build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityHandshake {
	pub package_id: String,
	pub package_version: String,
	pub source_commit: String,
	pub sdk_api_version: u32,
	pub min_engine_version: String,
	pub supported_targets: Vec<String>,
	pub formats: Vec<FormatCapability>,
}

/// Controlled read-only resource access boundary passed from Engine to SDK writers.
pub trait ResourceProvider {
	fn open_verified(&self, resource: &ResourceDescriptor) -> Result<Vec<u8>, String>;
}

/// Filesystem-backed `ResourceProvider` mapping resource IDs safely inside a staging root.
pub struct DirectoryResourceProvider {
	root: PathBuf,
}

impl DirectoryResourceProvider {
	pub fn new(root: PathBuf) -> Self {
		Self { root }
	}
}

impl ResourceProvider for DirectoryResourceProvider {
	fn open_verified(&self, resource: &ResourceDescriptor) -> Result<Vec<u8>, String> {
		let rel = Path::new(&resource.logical_path);
		if rel.is_absolute()
			|| rel
				.components()
				.any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
		{
			return Err(format!(
				"Rejected unsafe logical_path '{}' for resource '{}'",
				resource.logical_path, resource.id
			));
		}
		let full = self.root.join(rel);
		let mut f = File::open(&full)
			.map_err(|e| format!("Failed opening resource '{}' ({}): {e}", resource.id, full.display()))?;
		let mut buf = Vec::with_capacity(resource.size as usize);
		f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
		if buf.len() as u64 != resource.size {
			return Err(format!(
				"Resource '{}' size mismatch: expected {}, got {}",
				resource.id,
				resource.size,
				buf.len()
			));
		}
		let actual_sha = hex::encode(Sha256::digest(&buf));
		if actual_sha != resource.sha256 {
			return Err(format!(
				"Resource '{}' SHA-256 mismatch: expected {}, got {}",
				resource.id, resource.sha256, actual_sha
			));
		}
		Ok(buf)
	}
}

/// SDK Package manifest (`sdk/<platform>-<arch>-<os>/manifest.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkPackageManifest {
	pub schema: String,
	pub schema_version: u32,
	pub package_id: String,
	pub version: String,
	pub channel: ReleaseChannel,
	pub target_slug: String,
	pub os: String,
	pub architecture: String,
	pub source_repository: String,
	pub source_commit: String,
	pub sdk_api: String,
	pub engine_range: String,
	pub components: Vec<SdkComponentPin>,
	pub artifacts: Vec<SdkArtifactPin>,
	pub licenses: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkComponentPin {
	pub id: String,
	pub version: String,
	pub sha256: String,
	pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkArtifactPin {
	pub path: String,
	pub role: String,
	pub sha256: String,
	pub size: u64,
}

/// Signed SDK Catalog (`packagex-sdk-catalog` v1) listing Stable & Nightly entries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkCatalog {
	pub schema: String,
	pub schema_version: u32,
	pub catalog_revision: u64,
	pub generated_at: String,
	pub packages: Vec<SdkPackageManifest>,
	pub revocations: Vec<CatalogRevocation>,
	#[serde(default)]
	pub signature_b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogRevocation {
	pub package_id: String,
	pub version: String,
	pub reason: String,
	pub revoked_at: String,
}

impl SdkCatalog {
	pub fn canonical_sign_bytes(&self) -> Vec<u8> {
		serde_json::json!({
			"schema": self.schema,
			"schema_version": self.schema_version,
			"catalog_revision": self.catalog_revision,
			"generated_at": self.generated_at,
			"packages": self.packages,
			"revocations": self.revocations,
		})
		.to_string()
		.into_bytes()
	}

	pub fn sign_with_new_key(&mut self) -> String {
		let mut seed = [0u8; 32];
		OsRng.fill_bytes(&mut seed);
		let signing = SigningKey::from_bytes(&seed);
		let verifying = signing.verifying_key();
		let sig: Signature = signing.sign(&self.canonical_sign_bytes());
		self.signature_b64 = BASE64.encode(sig.to_bytes());
		hex::encode(verifying.as_bytes())
	}

	pub fn verify(&self, pubkey_hex: &str) -> Result<(), String> {
		let pk_bytes: [u8; 32] = hex::decode(pubkey_hex.trim())
			.map_err(|e| e.to_string())?
			.try_into()
			.map_err(|_| "Expected 32-byte Ed25519 pubkey".to_string())?;
		let verifying = VerifyingKey::from_bytes(&pk_bytes).map_err(|e| e.to_string())?;
		let sig_bytes = BASE64.decode(self.signature_b64.trim()).map_err(|e| e.to_string())?;
		let sig = Signature::from_slice(&sig_bytes).map_err(|e| e.to_string())?;
		verifying
			.verify(&self.canonical_sign_bytes(), &sig)
			.map_err(|_| "Catalog Ed25519 signature verification failed".to_string())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn nightly_identity_and_catalog_signature() {
		assert_eq!(validate_nightly_identity("nightly.a1b2c3d4").unwrap(), "a1b2c3d4");
		assert!(validate_nightly_identity("beta.12345678").is_err());

		let mut cat = SdkCatalog {
			schema: "packagex-sdk-catalog".to_string(),
			schema_version: 1,
			catalog_revision: 1,
			generated_at: "2026-12-21T00:00:00Z".to_string(),
			packages: vec![],
			revocations: vec![],
			signature_b64: String::new(),
		};
		let pk = cat.sign_with_new_key();
		assert!(cat.verify(&pk).is_ok());
	}
}
