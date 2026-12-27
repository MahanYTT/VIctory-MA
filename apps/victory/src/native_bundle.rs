//! Self-extracting bundle for the optional experimental native PC renderer tools.
//!
//! When `victory.exe` is built in release mode with the `native/` workspace already
//! compiled (or `VICTORY_EMBED_NATIVE_DIR` set), `apps/victory/build.rs` packs the
//! five native renderer binaries (`victory-native.exe`, `victory-native-host.exe`,
//! `victory_native_game.dll`, `victory-shadermaker.exe`, `victory-packtool.exe`)
//! into a single LZ4-block compressed archive embedded via `include_bytes!`.
//!
//! Normal D3D12.X gameplay never touches or extracts this bundle. When the player
//! launches Native (Beta) mode (via the launcher or `victory native ...`),
//! [`ensure_extracted`] unpacks any missing or mismatched files into a content-
//! addressed folder under `%LOCALAPPDATA%\victory\native\bin\<bundle_id>\`, cleans
//! up superseded bundle folders, and returns the path to `victory-native.exe`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

const MAGIC: &[u8; 8] = b"VNBNDL01";
const ENTRYPOINT: &str = "victory-native.exe";

/// Compressed native tools archive generated into `OUT_DIR` by `build.rs` (empty
/// in dev/CI builds when native tools are not embedded).
const EMBEDDED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/native_bundle.bin"));

/// Returns `true` when this `victory.exe` carries the embedded native renderer bundle.
pub fn is_embedded() -> bool {
    !EMBEDDED.is_empty()
}

/// Ensures the embedded native tools are extracted and verified on disk, returning
/// the path to `victory-native.exe` (`Ok(None)` when this build has no embedded bundle).
pub fn ensure_extracted() -> Result<Option<PathBuf>> {
    if EMBEDDED.is_empty() {
        return Ok(None);
    }
    let root = bundle_root();
    let exe = extract_bundle_into(EMBEDDED, &root)?;
    Ok(Some(exe))
}

fn bundle_root() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join("victory").join("native").join("bin");
    }
    std::env::temp_dir().join("victory-native-bin")
}

/// Unpacks `archive` into `<root>/<blake3_16>/`, verifying existing files before
/// rewriting and cleaning up superseded sibling directories.
fn extract_bundle_into(archive: &[u8], root: &Path) -> Result<PathBuf> {
    let entries = parse_bundle(archive)?;
    let bundle_id = blake3::hash(archive).to_hex()[..16].to_owned();
    let target_dir = root.join(&bundle_id);
    fs::create_dir_all(&target_dir)
        .with_context(|| format!("creating {}", target_dir.display()))?;

    let mut extracted_any = false;
    for entry in &entries {
        let dest = target_dir.join(entry.name);
        if file_matches(&dest, entry.raw_len, entry.raw_fnv1a) {
            continue;
        }
        let raw = lz4_decompress(entry.comp_data, entry.raw_len as usize)
            .with_context(|| format!("decompressing embedded {}", entry.name))?;
        ensure!(
            fnv1a64(&raw) == entry.raw_fnv1a,
            "checksum mismatch after decompressing embedded {}",
            entry.name
        );
        write_atomic(&dest, &raw)?;
        extracted_any = true;
    }

    if extracted_any {
        prune_old_bundles(root, &bundle_id);
    }

    let entry_exe = target_dir.join(ENTRYPOINT);
    ensure!(
        entry_exe.is_file(),
        "embedded native bundle did not contain {ENTRYPOINT}"
    );
    Ok(entry_exe)
}

struct Entry<'a> {
    name: &'a str,
    raw_len: u32,
    raw_fnv1a: u64,
    comp_data: &'a [u8],
}

fn parse_bundle(archive: &[u8]) -> Result<Vec<Entry<'_>>> {
    ensure!(
        archive.len() >= 12 && &archive[..8] == MAGIC,
        "invalid native bundle header"
    );
    let count = u32::from_le_bytes(archive[8..12].try_into().expect("4 bytes")) as usize;
    ensure!(count > 0 && count <= 32, "unexpected native bundle file count: {count}");

    let mut pos = 12usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        ensure!(pos + 2 <= archive.len(), "truncated native bundle name length");
        let name_len = u16::from_le_bytes([archive[pos], archive[pos + 1]]) as usize;
        pos += 2;
        ensure!(pos + name_len + 16 <= archive.len(), "truncated native bundle entry header");
        let name = std::str::from_utf8(&archive[pos..pos + name_len])
            .context("non-UTF-8 filename in native bundle")?;
        ensure!(
            !name.is_empty()
                && !name.contains('/')
                && !name.contains('\\')
                && !name.contains(".."),
            "unsafe filename in native bundle: {name:?}"
        );
        pos += name_len;
        let raw_len = u32::from_le_bytes(archive[pos..pos + 4].try_into().expect("4 bytes"));
        let raw_fnv1a = u64::from_le_bytes(archive[pos + 4..pos + 12].try_into().expect("8 bytes"));
        let comp_len = u32::from_le_bytes(archive[pos + 12..pos + 16].try_into().expect("4 bytes")) as usize;
        pos += 16;
        ensure!(
            pos.checked_add(comp_len).is_some_and(|end| end <= archive.len()),
            "truncated native bundle payload for {name}"
        );
        let comp_data = &archive[pos..pos + comp_len];
        pos += comp_len;
        entries.push(Entry { name, raw_len, raw_fnv1a, comp_data });
    }
    ensure!(pos == archive.len(), "trailing bytes in native bundle");
    Ok(entries)
}

fn file_matches(path: &Path, expected_len: u32, expected_fnv1a: u64) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if meta.len() != u64::from(expected_len) {
        return false;
    }
    fs::read(path).is_ok_and(|bytes| fnv1a64(&bytes) == expected_fnv1a)
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = dest.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, dest) {
        // Another process may have finished writing the exact same file concurrently.
        let _ = fs::remove_file(&tmp);
        if dest.is_file() && fs::read(dest).is_ok_and(|existing| existing == bytes) {
            return Ok(());
        }
        return Err(err).with_context(|| format!("renaming into {}", dest.display()));
    }
    Ok(())
}

fn prune_old_bundles(root: &Path, keep_id: &str) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()) && name != keep_id {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Decompresses one LZ4 raw block produced by `apps/victory/build.rs`.
fn lz4_decompress(src: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    if expected_len == 0 {
        ensure!(src.is_empty(), "non-empty compressed stream for empty file");
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(expected_len);
    let mut ip = 0usize;
    loop {
        ensure!(ip < src.len(), "truncated lz4 token");
        let token = src[ip];
        ip += 1;

        let mut lit_len = usize::from(token >> 4);
        if lit_len == 15 {
            loop {
                ensure!(ip < src.len(), "truncated lz4 literal length");
                let b = src[ip];
                ip += 1;
                lit_len = lit_len.checked_add(usize::from(b)).context("lz4 literal length overflow")?;
                if b != 255 {
                    break;
                }
            }
        }
        let lit_end = ip.checked_add(lit_len).context("lz4 literal slice overflow")?;
        ensure!(lit_end <= src.len(), "truncated lz4 literals");
        ensure!(
            out.len().checked_add(lit_len).is_some_and(|n| n <= expected_len),
            "lz4 literals overflow expected size"
        );
        out.extend_from_slice(&src[ip..lit_end]);
        ip = lit_end;

        if ip == src.len() {
            break;
        }

        ensure!(ip + 2 <= src.len(), "truncated lz4 match offset");
        let dist = usize::from(u16::from_le_bytes([src[ip], src[ip + 1]]));
        ip += 2;
        if dist == 0 || dist > out.len() {
            bail!("invalid lz4 match offset {dist} at output len {}", out.len());
        }

        let mut match_len = usize::from(token & 0x0f) + 4;
        if (token & 0x0f) == 15 {
            loop {
                ensure!(ip < src.len(), "truncated lz4 match length");
                let b = src[ip];
                ip += 1;
                match_len = match_len.checked_add(usize::from(b)).context("lz4 match length overflow")?;
                if b != 255 {
                    break;
                }
            }
        }
        ensure!(
            out.len().checked_add(match_len).is_some_and(|n| n <= expected_len),
            "lz4 match overflows expected size"
        );
        let start = out.len() - dist;
        if dist >= match_len {
            out.extend_from_within(start..start + match_len);
        } else {
            for i in 0..match_len {
                let b = out[start + i];
                out.push(b);
            }
        }
    }
    ensure!(
        out.len() == expected_len,
        "lz4 output size mismatch: got {}, expected {expected_len}",
        out.len()
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lz4_compress(src: &[u8]) -> Vec<u8> {
        if src.is_empty() {
            return Vec::new();
        }
        const MFLIMIT: usize = 12;
        const LAST_LITERALS: usize = 5;
        const MAX_DIST: usize = 65_535;
        const HASH_BITS: usize = 16;

        let mut out = Vec::with_capacity(src.len() / 2 + 64);
        let emit_len = |out: &mut Vec<u8>, mut extra: usize| {
            while extra >= 255 {
                out.push(255);
                extra -= 255;
            }
            out.push(extra as u8);
        };

        let mut anchor = 0usize;
        if src.len() >= MFLIMIT {
            let mut table = vec![0u32; 1 << HASH_BITS];
            let limit = src.len() - MFLIMIT;
            let match_limit = src.len() - LAST_LITERALS;
            let mut ip = 0usize;
            while ip <= limit {
                let v = u32::from_le_bytes([src[ip], src[ip + 1], src[ip + 2], src[ip + 3]]);
                let h = (v.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize;
                let cand = table[h] as usize;
                table[h] = ip as u32;
                if ip > cand && ip - cand <= MAX_DIST && src[cand..cand + 4] == src[ip..ip + 4] {
                    let lit_len = ip - anchor;
                    let mut mlen = 4usize;
                    while ip + mlen < match_limit && src[cand + mlen] == src[ip + mlen] {
                        mlen += 1;
                    }
                    let extra_mlen = mlen - 4;
                    out.push(((lit_len.min(15) as u8) << 4) | (extra_mlen.min(15) as u8));
                    if lit_len >= 15 {
                        emit_len(&mut out, lit_len - 15);
                    }
                    out.extend_from_slice(&src[anchor..ip]);
                    out.extend_from_slice(&((ip - cand) as u16).to_le_bytes());
                    if extra_mlen >= 15 {
                        emit_len(&mut out, extra_mlen - 15);
                    }
                    ip += mlen;
                    anchor = ip;
                    continue;
                }
                ip += 1;
            }
        }
        let lit_len = src.len() - anchor;
        out.push((lit_len.min(15) as u8) << 4);
        if lit_len >= 15 {
            emit_len(&mut out, lit_len - 15);
        }
        out.extend_from_slice(&src[anchor..]);
        out
    }

    fn build_archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(files.len() as u32).to_le_bytes());
        for &(name, raw) in files {
            let comp = lz4_compress(raw);
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            out.extend_from_slice(&fnv1a64(raw).to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&comp);
        }
        out
    }

    #[test]
    fn lz4_round_trips_empty_tiny_repetitive_and_incompressible_blocks() {
        let mut pseudo_random = vec![0u8; 4096];
        let mut s = 0x1234_5678_9abc_def0u64;
        for b in &mut pseudo_random {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            *b = s as u8;
        }
        let mut mixed = Vec::new();
        mixed.extend_from_slice(&vec![0xAB; 2000]);
        mixed.extend_from_slice(&pseudo_random);
        mixed.extend_from_slice(b"victory-native-repeating-pattern".repeat(120).as_slice());
        mixed.extend_from_slice(&pseudo_random[..777]);

        for sample in [
            &[][..],
            &[42][..],
            b"short text",
            &vec![0u8; 1024],
            &vec![b'X'; 4000],
            b"AB".repeat(500).as_slice(),
            &pseudo_random,
            &mixed,
        ] {
            let comp = lz4_compress(sample);
            let back = lz4_decompress(&comp, sample.len()).expect("lz4 decompress");
            assert_eq!(back, sample);
        }
    }

    #[test]
    fn bundle_extracts_verifies_repairs_and_prunes_old_versions() {
        let root = std::env::temp_dir().join(format!("victory-native-bundle-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let stale = root.join("0123456789abcdef");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("old.bin"), b"stale").unwrap();

        let payload_a = b"MZ\x90\x00".repeat(400);
        let payload_b = b"DLL_BODY_DATA_".repeat(300);
        let archive = build_archive(&[
            ("victory-native.exe", &payload_a),
            ("victory_native_game.dll", &payload_b),
        ]);

        let exe = extract_bundle_into(&archive, &root).expect("initial extract");
        assert!(exe.is_file());
        assert_eq!(fs::read(&exe).unwrap(), payload_a);
        assert_eq!(fs::read(exe.parent().unwrap().join("victory_native_game.dll")).unwrap(), payload_b);
        assert!(!stale.exists(), "old bundle folder should be pruned");

        // Corrupt a file on disk and confirm re-extraction repairs it cleanly.
        fs::write(&exe, b"corrupted").unwrap();
        let exe2 = extract_bundle_into(&archive, &root).expect("repair extract");
        assert_eq!(exe2, exe);
        assert_eq!(fs::read(&exe2).unwrap(), payload_a);

        let _ = fs::remove_dir_all(&root);
    }
}
