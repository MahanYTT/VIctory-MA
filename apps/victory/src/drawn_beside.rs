//! A drawable positioned with an offset matrix from its owner is not treated
//! as moving every frame (retail Series X|S 1.0.2.1, `VICTORY_DRAWN_BESIDE`).
//!
//! When submitting an object's state to its drawable, the title records how far
//! the drawable moved since the last frame as the owner's current position minus
//! the drawable's previous position. Drawables that carry their own matrix
//! (owner transform times a local offset, such as caps or bags on shop shelves)
//! therefore produced a constant non-zero displacement up to a metre every frame
//! even while stationary. Global-illumination probes discard cached history
//! wherever a ray hits moving geometry, causing the lighting around shelves to
//! reset and flicker every frame.
//!
//! For that drawable class (identified by its vtable entry for the previous
//! frame's matrix), this stub substitutes the drawable's own current position
//! written earlier in the same pass. Every other drawable class uses the owner
//! position unchanged.
//!
//! On by default; `0` leaves the title's code. (From a GPL-3.0-or-later port;
//! all four places were verified in the image.)

use crate::patch_util::{env_enabled_by_default, is_retail_1021, within};

/// `vmovdqa xmm0, [rbx+70h]` — owner position; `rdi` holds the drawable.
const PLACE: (usize, &[u8]) = (0x8_faa3, &[0xc5, 0xf9, 0x6f, 0x43, 0x70]);
/// Following instructions clobber `rax`, `rcx`, and flags before reading them.
const BEHIND: (usize, &[u8]) = (
    0x8_faa8,
    &[
        0xc5, 0xfb, 0x10, 0x3d, 0xe0, 0xa1, 0x0c, 0x06, 0x48, 0x8b, 0x07, 0x48, 0x8d, 0x74, 0x24,
        0x50, 0x48, 0x89, 0xf9, 0x48, 0x89, 0xf2,
    ],
);
/// `call [rax+0B8h]` — returns the drawable's previous-frame matrix.
const ASKS: (usize, &[u8]) = (0x8_fad5, &[0xff, 0x90, 0xb8, 0x00, 0x00, 0x00]);
/// Implementation of `[vtable+0B8h]` for drawables with their own offset matrix.
const OWN: (usize, &[u8]) = (
    0x55b_f750,
    &[
        0xc5, 0xf8, 0x28, 0x81, 0xf0, 0x01, 0x00, 0x00, 0xc5, 0xf8, 0x28, 0x89, 0x00, 0x02, 0x00,
        0x00,
    ],
);

/// Builds the replacement stub called at [`PLACE`], where `own` is `base + OWN.0`.
#[rustfmt::skip]
fn stub(own: usize) -> Vec<u8> {
    [
        &[0xc5, 0xf9, 0x6f, 0x43, 0x70][..],               // vmovdqa xmm0, [rbx+70h]
        &[0x48, 0x8b, 0x07],                               // mov rax, [rdi]
        &[0x48, 0xb9], &own.to_le_bytes(),                 // mov rcx, own
        &[0x48, 0x39, 0x88, 0xb8, 0x00, 0x00, 0x00],       // cmp [rax+0B8h], rcx
        &[0x75, 0x08],                                     // jne use_owner
        &[0xc5, 0xf9, 0x6f, 0x87, 0x90, 0x01, 0x00, 0x00], // vmovdqa xmm0, [rdi+190h]
        &[0xc3],                                           // use_owner: ret
    ]
    .concat()
}

/// # Safety
/// `base..base + size` is the mapped title image for retail 1.0.2.1 and none of
/// its threads are running yet.
unsafe fn place(base: usize, size: usize) -> Result<(), String> {
    for (at, bytes) in [PLACE, BEHIND, ASKS, OWN] {
        if !within(size, at, bytes.len()) {
            return Err(format!("title+{at:#x} outside image"));
        }
        // SAFETY: `at..at + bytes.len()` lies inside the mapped image.
        if unsafe { std::slice::from_raw_parts((base + at) as *const u8, bytes.len()) } != bytes {
            return Err(format!("unexpected code at title+{at:#x}"));
        }
    }
    // SAFETY: one whole instruction verified above; only `rax`, `rcx`, flags,
    // and `xmm0` are modified, and `BEHIND` overwrites `rax`/`rcx`/flags before
    // any read.
    unsafe { victory_loader::call_stub(base + PLACE.0, PLACE.1, &stub(base + OWN.0)) }
        .map_err(|e| e.to_string())
}

/// Installs the offset-drawable stationary fix before the title starts.
///
/// # Safety
/// `base..base + size` is the mapped title image for `hash`, and none of its
/// code runs yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !is_retail_1021(hash) || !env_enabled_by_default("VICTORY_DRAWN_BESIDE") {
        return;
    }
    // SAFETY: image hash and idle precondition guaranteed by caller.
    match unsafe { place(base, size) } {
        Ok(()) => tracing::info!(
            "offset drawables: own current position used instead of owner's (VICTORY_DRAWN_BESIDE)"
        ),
        Err(why) => tracing::warn!(%why, "offset drawables: left as the title has them (VICTORY_DRAWN_BESIDE)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C, align(16))]
    struct Object([u8; 0x200]);

    #[cfg(windows)]
    fn picked_origin(own: usize, vtable_fn: usize) -> u8 {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc,
        };
        #[rustfmt::skip]
        let caller = [
            0x57, 0x53,                   // push rdi; push rbx
            0x48, 0x89, 0xcf,             // mov rdi, rcx
            0x48, 0x89, 0xd3,             // mov rbx, rdx
            0xe8, 0x07, 0x00, 0x00, 0x00, // call stub
            0x66, 0x0f, 0x7e, 0xc0,       // movd eax, xmm0
            0x5b, 0x5f, 0xc3,             // pop rbx; pop rdi; ret
        ];
        let code = [&caller[..], &stub(own)].concat();
        let mut vtable = [0usize; 0x20];
        vtable[0xb8 / 8] = vtable_fn;
        let (mut drawable, mut owner) = (Object([0; 0x200]), Object([0; 0x200]));
        drawable.0[..8].copy_from_slice(&(vtable.as_ptr() as usize).to_le_bytes());
        drawable.0[0x190] = 1;
        owner.0[0x70] = 2;
        // SAFETY: dedicated executable test page never freed, larger than `code`.
        unsafe {
            let page = VirtualAlloc(
                std::ptr::null(),
                0x1000,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            );
            assert!(!page.is_null());
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.cast(), code.len());
            let run: extern "system" fn(*const Object, *const Object) -> u32 =
                std::mem::transmute(page);
            run(&drawable, &owner) as u8
        }
    }

    #[cfg(windows)]
    #[test]
    fn offset_drawable_uses_its_own_position_and_others_use_the_owner() {
        let own = 0x1_455b_f750;
        assert_eq!(
            [picked_origin(own, own), picked_origin(own, own + 0x10), picked_origin(own, 0)],
            [1, 2, 2]
        );
    }
}
