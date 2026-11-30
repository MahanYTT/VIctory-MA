//! Optional native PC DirectStorage file-to-memory bridge. Fails closed to Win32.
//! The DLLs are never loaded unless VICTORY_DSTORAGE_IO=windows is selected.
use std::{ffi::{c_char, c_void}, fs::File, os::windows::{ffi::OsStrExt, io::AsRawHandle}, sync::OnceLock};

type Open = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
type Read = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u64) -> i32;
type Close = unsafe extern "system" fn(*mut c_void);
type Limits = unsafe extern "system" fn(*mut u32, *mut u32, *mut u64);
struct Api { open: Open, read: Read, close: Close, limits: Option<Limits> }
#[link(name="kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(path: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *const c_void;
}
fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        let path = std::env::current_exe().ok()?.parent()?.join("victory-dstorage-bridge.dll");
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated path with restricted DLL search flags; the handle stays loaded for process lifetime.
        let lib = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), 0x100 | 0x1000) };
        if lib.is_null() { return None; }
        // SAFETY: `lib` is non-null and stays loaded; each symbol name is NUL-terminated.
        let open = unsafe { GetProcAddress(lib, c"victory_ds_open".as_ptr()) };
        // SAFETY: as above.
        let read = unsafe { GetProcAddress(lib, c"victory_ds_read".as_ptr()) };
        // SAFETY: as above.
        let close = unsafe { GetProcAddress(lib, c"victory_ds_close".as_ptr()) };
        if open.is_null() || read.is_null() || close.is_null() { return None; }
        // SAFETY: as above.
        let limits = unsafe { GetProcAddress(lib, c"victory_ds_get_limits".as_ptr()) };
        Some(Api {
            // SAFETY: non-null `victory_ds_open` export matches `Open` ABI.
            open: unsafe { std::mem::transmute::<*const c_void, Open>(open) },
            // SAFETY: non-null `victory_ds_read` export matches `Read` ABI.
            read: unsafe { std::mem::transmute::<*const c_void, Read>(read) },
            // SAFETY: non-null `victory_ds_close` export matches `Close` ABI.
            close: unsafe { std::mem::transmute::<*const c_void, Close>(close) },
            limits: if limits.is_null() {
                None
            } else {
                // SAFETY: non-null `victory_ds_get_limits` export matches `Limits` ABI.
                Some(unsafe { std::mem::transmute::<*const c_void, Limits>(limits) })
            },
        })
    }).as_ref()
}

pub(super) struct NativeFile { context: *mut c_void, api: &'static Api }
// SAFETY: the bridge owns a thread-safe file reference and per-thread queues/status buffers.
unsafe impl Send for NativeFile {}
// SAFETY: a shared borrow keeps `context` alive until every synchronous read completes.
unsafe impl Sync for NativeFile {}
impl NativeFile {
    pub(super) fn open(file: &File) -> Option<Self> {
        let api=api()?; let mut context=std::ptr::null_mut();
        // SAFETY: `file` is open and `&mut context` receives the bridge-allocated handle.
        let result=unsafe { (api.open)(file.as_raw_handle().cast(), &mut context) };
        (result >= 0 && !context.is_null()).then_some(Self { context, api })
    }
    pub(super) fn limits(&self) -> Option<(u32, u32, u64)> {
        let limits = self.api.limits?;
        let (mut slots, mut wait_ms, mut staging_bytes) = (0, 0, 0);
        // SAFETY: valid out pointers for the three limit fields.
        unsafe { limits(&mut slots, &mut wait_ms, &mut staging_bytes) };
        Some((slots, wait_ms, staging_bytes))
    }
    pub(super) fn read(&self, output: &mut [u8], offset: u64) -> Result<usize,i32> {
        let len=u32::try_from(output.len()).map_err(|_| -1)?;
        // SAFETY: `self.context` is live and `output` is writable for `len` bytes until the read finishes.
        let hr=unsafe { (self.api.read)(self.context, output.as_mut_ptr().cast(), len, offset) };
        if hr < 0 { Err(hr) } else { Ok(output.len()) }
    }
}
impl Drop for NativeFile {
    fn drop(&mut self) {
        // SAFETY: `self.context` is owned by `NativeFile` and closed once on drop.
        unsafe { (self.api.close)(self.context) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, sync::Arc};
    #[test]
    #[ignore = "requires the experimental bridge and Microsoft runtime DLLs beside the test executable"]
    fn native_byte_parity_and_eof() {
        let path=std::env::temp_dir().join(format!("victory-ds-test-{}", std::process::id()));
        let src: Vec<u8>=(0..1_000_000u32).map(|x| ((x*17+(x>>9))&255) as u8).collect();
        let mut f=File::create(&path).unwrap(); f.write_all(&src).unwrap(); drop(f);
        let f=File::open(&path).unwrap(); eprintln!("opening native"); let native=Arc::new(NativeFile::open(&f).expect("bridge and runtime available")); eprintln!("opened native");
        let mut threads=vec![];
        for n in 0..4 { let native=native.clone(); let src=src.clone(); threads.push(std::thread::spawn(move || {
            for i in 0..50 { if i == 0 {eprintln!("worker {n} start");} let offset=n*50000+i*239; let mut b=vec![0;8193]; native.read(&mut b,offset as u64).unwrap(); assert_eq!(b,&src[offset..offset+b.len()]); }
        })); }
        eprintln!("joining"); for t in threads {t.join().unwrap()}; eprintln!("joined");
        assert!(native.read(&mut [0;16],1_000_001).is_err());
        drop(native); drop(f); std::fs::remove_file(path).unwrap();
    }
}
