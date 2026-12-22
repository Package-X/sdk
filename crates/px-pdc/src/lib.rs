//! `px-pdc` — Payload Deduplication and Compression engine using whole-file
//! deduplication, pinned FastCDC (`v2020`) content-defined chunking, Zstandard
//! compression with incompressible-format skip heuristics, and full SHA-256 verification.

use fastcdc::v2020::FastCDC;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;

/// Pinned FastCDC parameters (`plan/architecture/payload-optimization.md`).
pub const CDC_MIN_SIZE: u32 = 64 * 1024;
pub const CDC_AVG_SIZE: u32 = 256 * 1024;
pub const CDC_MAX_SIZE: u32 = 1024 * 1024;

/// Codec applied to an individual stored chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChunkCodec {
	Raw,
	Zstd,
}

/// Stored unique content chunk in the PDC pool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredChunk {
	pub sha256: String,
	pub uncompressed_size: u64,
	pub codec: ChunkCodec,
	pub data: Vec<u8>,
}

/// Logical file reconstruction recipe referencing unique chunk digests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PdcFileRecipe {
	pub logical_path: String,
	pub file_sha256: String,
	pub size: u64,
	pub chunk_hashes: Vec<String>,
}

/// Measured deduplication & compression statistics returned to the Engine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PdcReport {
	pub input_files: usize,
	pub input_bytes: u64,
	pub whole_file_dup_bytes: u64,
	pub chunk_dup_bytes: u64,
	pub unique_uncompressed_bytes: u64,
	pub compressed_bytes: u64,
	pub skipped_precompressed_bytes: u64,
}

/// Complete PDC archive index + unique chunk store.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PdcBundle {
	pub chunker_id: String,
	pub zstd_level: i32,
	pub chunks: BTreeMap<String, StoredChunk>,
	pub files: Vec<PdcFileRecipe>,
	pub report: PdcReport,
}

/// Returns true for extensions that are already compressed/encrypted and should skip recompression.
fn is_precompressed_ext(path: &str) -> bool {
	let lower = path.to_lowercase();
	[
		".png", ".jpg", ".jpeg", ".webp", ".avif", ".mp4", ".webm", ".zip", ".jar", ".asar",
		".zst", ".gz", ".xz", ".7z",
	]
	.iter()
	.any(|ext| lower.ends_with(ext))
}

/// Runs whole-file dedup + FastCDC chunking + selective `zstd` compression on logical files.
pub fn build_pdc_bundle(inputs: &[(String, Vec<u8>)], zstd_level: i32) -> Result<PdcBundle, String> {
	let mut sorted: Vec<&(String, Vec<u8>)> = inputs.iter().collect();
	sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

	let mut chunks: BTreeMap<String, StoredChunk> = BTreeMap::new();
	let mut seen_files: HashMap<String, Vec<String>> = HashMap::new();
	let mut files = Vec::with_capacity(sorted.len());
	let mut report = PdcReport {
		input_files: sorted.len(),
		..Default::default()
	};

	let level = zstd_level.clamp(1, 22);

	for (path, bytes) in sorted {
		let file_sha = hex::encode(Sha256::digest(bytes));
		report.input_bytes += bytes.len() as u64;

		// 1. Whole-file deduplication first.
		if let Some(existing_chunks) = seen_files.get(&file_sha) {
			report.whole_file_dup_bytes += bytes.len() as u64;
			files.push(PdcFileRecipe {
				logical_path: path.clone(),
				file_sha256: file_sha,
				size: bytes.len() as u64,
				chunk_hashes: existing_chunks.clone(),
			});
			continue;
		}

		let skip_compress = is_precompressed_ext(path);
		let mut file_chunk_hashes = Vec::new();

		if bytes.is_empty() {
			let empty_sha = hex::encode(Sha256::digest(&[]));
			chunks.entry(empty_sha.clone()).or_insert(StoredChunk {
				sha256: empty_sha.clone(),
				uncompressed_size: 0,
				codec: ChunkCodec::Raw,
				data: Vec::new(),
			});
			file_chunk_hashes.push(empty_sha);
		} else {
			let chunker = FastCDC::new(bytes, CDC_MIN_SIZE, CDC_AVG_SIZE, CDC_MAX_SIZE);
			for chunk in chunker {
				let slice = &bytes[chunk.offset..chunk.offset + chunk.length];
				let c_sha = hex::encode(Sha256::digest(slice));
				file_chunk_hashes.push(c_sha.clone());

				if chunks.contains_key(&c_sha) {
					report.chunk_dup_bytes += slice.len() as u64;
					continue;
				}

				report.unique_uncompressed_bytes += slice.len() as u64;
				let (codec, stored_data) = if skip_compress {
					report.skipped_precompressed_bytes += slice.len() as u64;
					(ChunkCodec::Raw, slice.to_vec())
				} else {
					let mut enc = zstd::stream::Encoder::new(Vec::new(), level)
						.map_err(|e| format!("zstd init failed: {e}"))?;
					enc.write_all(slice).map_err(|e| e.to_string())?;
					let comp = enc.finish().map_err(|e| e.to_string())?;
					// Store raw bytes when compression does not reduce size.
					if comp.len() < slice.len() {
						(ChunkCodec::Zstd, comp)
					} else {
						(ChunkCodec::Raw, slice.to_vec())
					}
				};

				report.compressed_bytes += stored_data.len() as u64;
				chunks.insert(
					c_sha.clone(),
					StoredChunk {
						sha256: c_sha,
						uncompressed_size: slice.len() as u64,
						codec,
						data: stored_data,
					},
				);
			}
		}

		seen_files.insert(file_sha.clone(), file_chunk_hashes.clone());
		files.push(PdcFileRecipe {
			logical_path: path.clone(),
			file_sha256: file_sha,
			size: bytes.len() as u64,
			chunk_hashes: file_chunk_hashes,
		});
	}

	Ok(PdcBundle {
		chunker_id: "fastcdc-v2020-64k-256k-1m".to_string(),
		zstd_level: level,
		chunks,
		files,
		report,
	})
}

/// Reconstructs and SHA-256 verifies a logical file from a `PdcBundle`.
pub fn reconstruct_and_verify(bundle: &PdcBundle, logical_path: &str) -> Result<Vec<u8>, String> {
	let recipe = bundle
		.files
		.iter()
		.find(|f| f.logical_path == logical_path)
		.ok_or_else(|| format!("File '{logical_path}' missing in PDC bundle"))?;

	let mut out = Vec::with_capacity(recipe.size as usize);
	for c_hash in &recipe.chunk_hashes {
		let chunk = bundle
			.chunks
			.get(c_hash)
			.ok_or_else(|| format!("Missing chunk '{c_hash}'"))?;
		let raw = match chunk.codec {
			ChunkCodec::Raw => chunk.data.clone(),
			ChunkCodec::Zstd => zstd::stream::decode_all(chunk.data.as_slice())
				.map_err(|e| format!("Chunk '{c_hash}' zstd decode failed: {e}"))?,
		};
		let actual_c_sha = hex::encode(Sha256::digest(&raw));
		if &actual_c_sha != c_hash {
			return Err(format!("Chunk '{c_hash}' digest mismatch: got {actual_c_sha}"));
		}
		out.extend_from_slice(&raw);
	}

	let actual_file_sha = hex::encode(Sha256::digest(&out));
	if actual_file_sha != recipe.file_sha256 {
		return Err(format!(
			"Reconstructed file '{logical_path}' digest mismatch: expected {}, got {actual_file_sha}",
			recipe.file_sha256
		));
	}
	Ok(out)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn deduplicates_identical_files_and_reconstructs() {
		let big = vec![b'A'; 4096];
		let inputs = vec![
			("bin/a.bin".to_string(), big.clone()),
			("bin/b.bin".to_string(), big.clone()),
			("assets/logo.png".to_string(), vec![1, 2, 3, 4]),
		];
		let bundle = build_pdc_bundle(&inputs, 12).unwrap();
		assert_eq!(bundle.report.whole_file_dup_bytes, 4096);
		assert_eq!(bundle.report.skipped_precompressed_bytes, 4);
		assert_eq!(reconstruct_and_verify(&bundle, "bin/b.bin").unwrap(), big);
	}
}
