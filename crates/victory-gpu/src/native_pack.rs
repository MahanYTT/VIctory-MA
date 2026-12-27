//! `render.pack`: translated native programs stored in a single indexed file.
//!
//! Layout (all integers little-endian):
//! - Header (16 bytes): `VICTORY2`, program count (`u32`), zero (`u32`).
//! - Index (`count * 56` bytes, sorted by key): hash (`u64`), stage (`u8`),
//!   form (`u8`), zero (`u16`), code length (`u32`), file offset (`u64`),
//!   binding fingerprint (16 bytes), first 8 bytes of code BLAKE3, binding
//!   interface length (`u32`), zero (`u32`).
//! - Payload: for each program, its binding interface followed by its DXIL code.

use std::collections::HashMap;
use std::fs::File;
use std::io::ErrorKind;
use std::os::windows::fs::FileExt;
use std::path::Path;

#[path = "pack_format.rs"]
mod format;
pub(crate) use format::{ENTRY, HEAD, MAGIC};

/// Which translation form of a program an entry represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Form(u8);

impl Form {
    /// Standard form: `lean` disables binding promotion; `strips` marks stripped post-FX.
    pub(crate) fn new(lean: bool, strips: victory_shader::emit::Strips) -> Self {
        let bit = |on: bool, at: u8| u8::from(on) << at;
        Self(
            bit(lean, 0)
                | bit(strips.vignette, 4)
                | bit(strips.gradient, 5)
                | bit(strips.dof, 6)
                | bit(strips.heat_haze, 7),
        )
    }

    /// Encoded form byte stored in the pack index.
    pub(crate) fn number(self) -> u8 {
        self.0
    }

    /// Decodes `(lean, strips)` from the form byte.
    pub(crate) fn parts(self) -> (bool, victory_shader::emit::Strips) {
        let bit = |at: u8| self.0 >> at & 1 != 0;
        (
            bit(0),
            victory_shader::emit::Strips {
                vignette: bit(4),
                gradient: bit(5),
                dof: bit(6),
                heat_haze: bit(7),
            },
        )
    }

    /// Linked mesh/pixel pair half (`victory_shader::emit::link_mesh` / `link_pixel`).
    pub(crate) fn joined(lean: bool) -> Self {
        Self(u8::from(lean) | 2)
    }
}

/// `(hash, stage_place, form)`.
pub(crate) type Key = (u64, u8, Form);

#[derive(Debug, Clone, Copy)]
struct Entry {
    at: u64,
    face: u32,
    len: u32,
    mark: [u8; 16],
    check: [u8; 8],
}

pub(crate) struct Pack {
    file: File,
    index: HashMap<Key, Entry>,
}

fn read_at(file: &File, mut into: &mut [u8], mut at: u64) -> Result<(), String> {
    while !into.is_empty() {
        match file.seek_read(into, at) {
            Ok(0) => return Err("it ends too early".to_owned()),
            Ok(n) => {
                into = &mut into[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("unreadable: {e}")),
        }
    }
    Ok(())
}

pub(crate) fn check_of(code: &[u8]) -> [u8; 8] {
    blake3::hash(code).as_bytes()[..8].try_into().expect("eight of 32 bytes")
}

impl Pack {
    /// Opens an existing pack at `path`; returns `Ok(None)` when absent.
    pub(crate) fn open(path: &Path) -> Result<Option<Self>, String> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("unreadable: {e}")),
        };
        let size = file.metadata().map_err(|e| format!("unreadable: {e}"))?.len();
        let mut head = [0; HEAD];
        read_at(&file, &mut head, 0)?;
        if head[..8] != MAGIC {
            return Err("not a pack of native programs".to_owned());
        }
        let count = u32::from_le_bytes(head[8..12].try_into().expect("four bytes")) as usize;
        let data = (HEAD + count.checked_mul(ENTRY).ok_or("too many programs")?) as u64;
        if data > size {
            return Err(format!("a list of {count} programs in {size} bytes"));
        }
        let mut list = vec![0; count * ENTRY];
        read_at(&file, &mut list, HEAD as u64)?;
        let mut index = HashMap::with_capacity(count);
        for e in list.chunks_exact(ENTRY) {
            let u64_at = |at: usize| u64::from_le_bytes(e[at..at + 8].try_into().expect("eight bytes"));
            let len = u32::from_le_bytes(e[12..16].try_into().expect("four bytes"));
            let entry = Entry {
                at: u64_at(16),
                face: u32::from_le_bytes(e[48..52].try_into().expect("four bytes")),
                len,
                mark: e[24..40].try_into().expect("sixteen bytes"),
                check: e[40..48].try_into().expect("eight bytes"),
            };
            if entry.at < data || entry.at.checked_add(u64::from(entry.face) + u64::from(len)).is_none_or(|end| end > size) {
                return Err(format!("program {:016x} lies outside the file", u64_at(0)));
            }
            if index.insert((u64_at(0), e[8], Form(e[9])), entry).is_some() {
                return Err(format!("program {:016x} stands in it twice", u64_at(0)));
            }
        }
        Ok(Some(Self { file, index }))
    }

    pub(crate) fn len(&self) -> usize {
        self.index.len()
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = Key> + '_ {
        self.index.keys().copied()
    }

    /// `(mark, check, face_len, code_len)` for `key`.
    pub(crate) fn sizes(&self, key: Key) -> Option<([u8; 16], [u8; 8], u32, u32)> {
        self.index.get(&key).map(|e| (e.mark, e.check, e.face, e.len))
    }

    /// Binding interface bytes for `key`, if present.
    pub(crate) fn face(&self, key: Key) -> Option<Vec<u8>> {
        let entry = self.index.get(&key).filter(|e| e.face > 0)?;
        let mut face = vec![0; entry.face as usize];
        read_at(&self.file, &mut face, entry.at).ok()?;
        Some(face)
    }

    /// DXIL code bytes for `key`, verified against its stored digest.
    pub(crate) fn code(&self, key: Key) -> Result<Vec<u8>, String> {
        let entry = self.index.get(&key).ok_or("not in the pack")?;
        let mut code = vec![0; entry.len as usize];
        read_at(&self.file, &mut code, entry.at + u64::from(entry.face))?;
        if check_of(&code) != entry.check {
            return Err("its bytes are not those that were packed".to_owned());
        }
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::{ENTRY, Form, HEAD, MAGIC, Pack, check_of};
    use victory_shader::emit::Strips;

    type Program = (u64, u8, u8, [u8; 16], Vec<u8>, Vec<u8>);

    fn program(hash: u64, stage: u8, form: u8, mark: u8, face: &[u8], code: &[u8]) -> Program {
        (hash, stage, form, [mark; 16], face.to_vec(), code.to_vec())
    }

    fn pack(programs: &[Program]) -> Vec<u8> {
        let mut at = (HEAD + ENTRY * programs.len()) as u64;
        let mut out = MAGIC.to_vec();
        out.extend((programs.len() as u32).to_le_bytes());
        out.extend([0; 4]);
        for (hash, stage, form, mark, face, code) in programs {
            out.extend(hash.to_le_bytes());
            out.extend([*stage, *form, 0, 0]);
            out.extend((code.len() as u32).to_le_bytes());
            out.extend(at.to_le_bytes());
            out.extend(mark);
            out.extend(check_of(code));
            out.extend((face.len() as u32).to_le_bytes());
            out.extend([0; 4]);
            at += (face.len() + code.len()) as u64;
        }
        for (.., face, code) in programs {
            out.extend(face);
            out.extend(code);
        }
        out
    }

    fn opened(name: &str, bytes: &[u8]) -> Result<Option<Pack>, String> {
        let path = std::env::temp_dir().join(format!("victory-pack-{}-{name}.pack", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let pack = Pack::open(&path);
        let _ = std::fs::remove_file(&path);
        pack
    }

    #[test]
    fn each_form_round_trips_and_corrupt_packs_are_rejected() {
        let lean = Form::new(true, Strips::default());
        assert_eq!(lean.parts(), (true, Strips::default()));
        let bytes = pack(&[
            program(7, 3, 0, 0xAB, b"bindings", b"usual"),
            program(7, 3, lean.0, 1, b"", b"lean"),
        ]);
        let p = opened("forms", &bytes).unwrap().unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p.code((7, 3, Form(0))).unwrap(), b"usual");
        assert_eq!(p.face((7, 3, Form(0))).unwrap(), b"bindings");
        assert_eq!(p.code((7, 3, lean)).unwrap(), b"lean");
        assert!(p.face((7, 3, lean)).is_none());
        assert!(opened("bad-magic", b"VICTORY1........").is_err());
        assert!(opened("truncated", &bytes[..bytes.len() - 1]).is_err());
        let mut corrupted = bytes.clone();
        *corrupted.last_mut().unwrap() ^= 1;
        let cp = opened("corrupt", &corrupted).unwrap().unwrap();
        assert!(cp.code((7, 3, lean)).is_err());
    }
}
