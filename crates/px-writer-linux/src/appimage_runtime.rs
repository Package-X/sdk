//! `px-appimage-runtime` — Real Type-2 AppImage ELF runtime header.
//! Locates the appended SquashFS superblock (`hsqs`) at the end of its own
//! ELF image via `goblin`, extracts the SquashFS `AppDir` via `backhand`,
//! and executes `AppRun` (or `--appimage-extract` / `--appimage-offset`).

use backhand::{FilesystemReader, InnerNode};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::process::{self, Command};

fn main() {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let exe = match std::env::current_exe() {
		Ok(p) => p,
		Err(e) => {
			eprintln!("px-appimage-runtime: failed locating exe: {e}");
			process::exit(1);
		}
	};

	let offset = match find_squashfs_offset(&exe) {
		Ok(o) => o,
		Err(e) => {
			eprintln!("px-appimage-runtime: {e}");
			process::exit(1);
		}
	};

	if args.iter().any(|a| a == "--appimage-offset") {
		println!("{offset}");
		return;
	}

	let f = File::open(&exe).unwrap_or_else(|e| {
		eprintln!("px-appimage-runtime: open failed: {e}");
		process::exit(1);
	});
	let mut reader = BufReader::new(f);
	let fs_reader = FilesystemReader::from_reader_with_offset(&mut reader, offset).unwrap_or_else(|e| {
		eprintln!("px-appimage-runtime: invalid SquashFS at offset {offset}: {e}");
		process::exit(1);
	});

	let extract_only = args.iter().any(|a| a == "--appimage-extract");
	let target_dir = if extract_only {
		PathBuf::from("squashfs-root")
	} else {
		std::env::temp_dir().join(format!("appimage-mount-{}", std::process::id()))
	};
	if !extract_only && target_dir.exists() {
		let _ = fs::remove_dir_all(&target_dir);
	}
	fs::create_dir_all(&target_dir).unwrap_or_else(|e| {
		eprintln!("px-appimage-runtime: mkdir failed: {e}");
		process::exit(1);
	});

	// Extract files, dirs, and symlinks from the SquashFS tree.
	for node in fs_reader.files() {
		let rel = node.fullpath.strip_prefix("/").unwrap_or(&node.fullpath);
		if rel.as_os_str().is_empty() {
			continue;
		}
		let dest = target_dir.join(rel);
		match &node.inner {
			InnerNode::Dir(_) => {
				let _ = fs::create_dir_all(&dest);
			}
			InnerNode::File(f_node) => {
				if let Some(p) = dest.parent() {
					let _ = fs::create_dir_all(p);
				}
				let mut out = File::create(&dest).unwrap();
				let mut r = fs_reader.file(f_node).reader();
				std::io::copy(&mut r, &mut out).unwrap();
				#[cfg(unix)]
				{
					use std::os::unix::fs::PermissionsExt;
					let mode = u32::from(node.header.permissions);
					let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(mode));
				}
			}
			InnerNode::Symlink(sym) => {
				if let Some(p) = dest.parent() {
					let _ = fs::create_dir_all(p);
				}
				#[cfg(unix)]
				{
					let _ = std::os::unix::fs::symlink(&sym.link, &dest);
				}
			}
			_ => {}
		}
	}

	if extract_only {
		println!("Extracted AppDir to {}", target_dir.display());
		return;
	}

	let apprun = target_dir.join("AppRun");
	let status = Command::new(&apprun)
		.env("APPDIR", &target_dir)
		.args(&args)
		.status();
	let _ = fs::remove_dir_all(&target_dir);

	match status {
		Ok(s) => process::exit(s.code().unwrap_or(1)),
		Err(e) => {
			eprintln!("px-appimage-runtime: failed running AppRun: {e}");
			process::exit(1);
		}
	}
}

/// Computes the ELF image end offset using ELF64 headers and verifies an actual SquashFS superblock.
fn find_squashfs_offset(exe: &PathBuf) -> Result<u64, String> {
	let mut f = File::open(exe).map_err(|e| e.to_string())?;
	let file_len = f.metadata().map_err(|e| e.to_string())?.len();
	let mut ehdr = [0u8; 64];
	f.read_exact(&mut ehdr).map_err(|e| e.to_string())?;

	let mut candidates = Vec::new();
	if &ehdr[0..4] == b"\x7fELF" && ehdr[4] == 2 {
		// ELF64 header offsets: e_phoff=32, e_shoff=40, e_phentsize=54, e_phnum=56, e_shentsize=58, e_shnum=60
		let e_phoff = u64::from_le_bytes(ehdr[32..40].try_into().unwrap());
		let e_shoff = u64::from_le_bytes(ehdr[40..48].try_into().unwrap());
		let e_phentsize = u16::from_le_bytes(ehdr[54..56].try_into().unwrap()) as u64;
		let e_phnum = u16::from_le_bytes(ehdr[56..58].try_into().unwrap()) as u64;
		let e_shentsize = u16::from_le_bytes(ehdr[58..60].try_into().unwrap()) as u64;
		let e_shnum = u16::from_le_bytes(ehdr[60..62].try_into().unwrap()) as u64;

		if e_shoff > 0 && e_shnum > 0 {
			candidates.push(e_shoff + e_shentsize * e_shnum);
		}
		if e_phoff > 0 && e_phnum > 0 && e_phentsize >= 56 {
			let mut max_ph_end = 0u64;
			for i in 0..e_phnum {
				let mut ph = vec![0u8; e_phentsize as usize];
				if f.seek(SeekFrom::Start(e_phoff + i * e_phentsize)).is_ok() && f.read_exact(&mut ph).is_ok() {
					let p_offset = u64::from_le_bytes(ph[8..16].try_into().unwrap());
					let p_filesz = u64::from_le_bytes(ph[32..40].try_into().unwrap());
					max_ph_end = max_ph_end.max(p_offset + p_filesz);
				}
			}
			if max_ph_end > 0 {
				candidates.push(max_ph_end);
			}
		}
	}

	for off in candidates {
		if verify_squashfs_at(&mut f, off) {
			return Ok(off);
		}
	}

	// Fallback: scan 4-byte aligned offsets from end of file for a valid SquashFS reader.
	let mut pos = 0u64;
	let mut buf = vec![0u8; 65536];
	while pos < file_len {
		f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
		let read_n = f.read(&mut buf).map_err(|e| e.to_string())?;
		if read_n < 4 {
			break;
		}
		for i in 0..=read_n - 4 {
			if &buf[i..i + 4] == b"hsqs" {
				let found = pos + i as u64;
				if found > 65536 && verify_squashfs_at(&mut f, found) {
					return Ok(found);
				}
			}
		}
		if read_n < buf.len() {
			break;
		}
		pos += (read_n - 3) as u64;
	}

	Err("No appended SquashFS (`hsqs`) found in AppImage".to_string())
}

fn verify_squashfs_at(f: &mut File, off: u64) -> bool {
	if f.seek(SeekFrom::Start(off)).is_err() {
		return false;
	}
	let mut magic = [0u8; 4];
	if f.read_exact(&mut magic).is_err() || &magic != b"hsqs" {
		return false;
	}
	let mut r = BufReader::new(f.try_clone().unwrap());
	FilesystemReader::from_reader_with_offset(&mut r, off).is_ok()
}
