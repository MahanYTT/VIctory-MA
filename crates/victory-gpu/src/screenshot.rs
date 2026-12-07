//! Full-resolution screenshots the title (`XAppCaptureTakeScreenshot`, in
//! `victory_hle`) or the player (`F12`) asks for: the next frame the host
//! presents is copied into a read-back buffer on the present command list,
//! retired non-blocking alongside the submission's fence, and encoded as an
//! RGB PNG on a background thread (`victory-screenshot`) once the copy has
//! finished on the GPU.
//!
//! shortcut: the frame after the call, not the one on screen at the call
//! (a flip-model back buffer holds nothing once presented); the title's
//! next frame is what it drew for the photo, give or take its interface.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D12::*;
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::Common::*;

static HAS_PENDING: AtomicBool = AtomicBool::new(false);
static PENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Asks for the next presented frame to be saved as a PNG at `path`.
pub fn request(path: PathBuf) {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    pending.push(path);
    HAS_PENDING.store(true, Ordering::Relaxed);
}

/// Fast lock-free check for whether any screenshot request is queued.
pub(crate) fn pending() -> bool {
    HAS_PENDING.load(Ordering::Relaxed)
}

/// Where the frame being presented now is to be saved, if a screenshot is
/// asked for (one per frame).
pub(crate) fn take() -> Option<PathBuf> {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    let next = (!pending.is_empty()).then(|| pending.remove(0));
    HAS_PENDING.store(!pending.is_empty(), Ordering::Relaxed);
    next
}

/// Records a copy of subresource `sub` of `texture` (in the copy-source
/// state) into a new read-back buffer on `list`: the buffer and the rows'
/// footprint.
#[cfg(windows)]
pub(crate) fn read_back(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    sub: u32,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total = 0;
    // SAFETY: a live texture; outputs for one subresource.
    unsafe {
        let desc = texture.GetDesc();
        device.GetCopyableFootprints(
            &desc,
            sub,
            1,
            0,
            Some(&mut footprint),
            None,
            None,
            Some(&mut total),
        );
    }
    let pitch_bytes =
        u64::from(footprint.Footprint.RowPitch) * u64::from(footprint.Footprint.Height);
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: total.max(pitch_bytes),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; an open list; locations naming live resources.
    unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
            .ok()?;
        let buffer = buffer?;
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: sub,
            },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        Some((buffer, footprint))
    }
}

/// Holds a read-back buffer until `crate::host::retire` drops it after the
/// present command list's fence has completed on the GPU, then maps the
/// buffer and spawns `"victory-screenshot"` to encode and write the PNG.
#[cfg(windows)]
pub(crate) struct DeferredSave {
    pub(crate) path: PathBuf,
    pub(crate) buffer: ID3D12Resource,
    pub(crate) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub(crate) hdr_pq: bool,
}

// SAFETY: `ID3D12Resource` is a free-threaded COM pointer and all other fields are plain data.
#[cfg(windows)]
unsafe impl Send for DeferredSave {}

#[cfg(windows)]
impl Drop for DeferredSave {
    fn drop(&mut self) {
        save(self.path.clone(), &self.buffer, &self.footprint, self.hdr_pq);
    }
}

/// Saves the frame read back into `buffer` (its GPU copy has finished) as an
/// RGB PNG at `path`: the rows are copied out here, then encoded and written
/// on a `"victory-screenshot"` thread.
#[cfg(windows)]
pub(crate) fn save(
    path: PathBuf,
    buffer: &ID3D12Resource,
    footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    hdr_pq: bool,
) {
    let f = footprint.Footprint;
    let (width, height, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
    let Some(kind) = Kind::of(f.Format) else {
        tracing::warn!(
            format = f.Format.0,
            "screenshot not saved: unsupported back-buffer format"
        );
        return;
    };
    let mut data = std::ptr::null_mut();
    // SAFETY: `retire` only drops `DeferredSave` after the submission's fence
    // has completed; the read-back buffer was sized to at least `pitch * height`.
    let rows = unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() || data.is_null() {
            tracing::warn!("screenshot not saved: the read-back buffer did not map");
            return;
        }
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * height).to_vec();
        buffer.Unmap(0, None);
        rows
    };
    let write = move || {
        let png = encode_png(
            width as u32,
            height as u32,
            &filtered_rgb(kind, width, height, pitch, &rows, hdr_pq),
        );
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, png));
        match written {
            Ok(()) => tracing::info!(path = %path.display(), width, height, "screenshot saved"),
            Err(e) => tracing::warn!(error = %e, path = %path.display(), "screenshot not saved"),
        }
    };
    if let Err(e) = std::thread::Builder::new()
        .name("victory-screenshot".into())
        .spawn(write)
    {
        tracing::warn!(error = %e, "screenshot not saved: could not spawn worker thread");
    }
}

/// The pixel layouts [`save`] reads.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Rgba8,
    Bgra8,
    Rgb10A2,
    Rgba16f,
}

#[cfg(any(windows, test))]
impl Kind {
    #[cfg(windows)]
    fn of(format: DXGI_FORMAT) -> Option<Kind> {
        Some(match format {
            DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => Kind::Rgba8,
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => Kind::Bgra8,
            DXGI_FORMAT_R10G10B10A2_UNORM => Kind::Rgb10A2,
            DXGI_FORMAT_R16G16B16A16_FLOAT => Kind::Rgba16f,
            _ => return None,
        })
    }

    fn bytes_per_pixel(self) -> usize {
        match self {
            Kind::Rgba8 | Kind::Bgra8 | Kind::Rgb10A2 => 4,
            Kind::Rgba16f => 8,
        }
    }
}

#[cfg(any(windows, test))]
fn half_to_f32(h: u16) -> f32 {
    let sign = (h >> 15) as u32;
    let exp = ((h >> 10) & 0x1f) as i32;
    let man = (h & 0x3ff) as f32;
    let v = match exp {
        0 => man * 2f32.powi(-24),
        31 if man == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        e => (1.0 + man / 1024.0) * 2f32.powi(e - 15),
    };
    if sign == 1 { -v } else { v }
}

#[cfg(any(windows, test))]
fn linear_to_srgb_u8(v: f32) -> u8 {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    let c = v.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

#[cfg(any(windows, test))]
#[allow(clippy::excessive_precision)]
fn pq_to_srgb_u8(c10: u32) -> u8 {
    let e = (c10.min(0x3ff) as f32) / 1023.0;
    if e <= 0.0 {
        return 0;
    }
    let p = e.powf(1.0 / 78.84375);
    let num = (p - 0.8359375).max(0.0);
    let den = (18.8515625 - 18.6875 * p).max(1e-6);
    let nits = (num / den).powf(1.0 / 0.1593017578) * 10_000.0;
    let l = nits / 203.0;
    let mapped = l / (1.0 + l);
    linear_to_srgb_u8(mapped)
}

/// PNG scanlines of 8-bit RGB (filter byte 0, then the pixels) from rows
/// `pitch` bytes apart.
#[cfg(any(windows, test))]
fn filtered_rgb(
    kind: Kind,
    width: usize,
    height: usize,
    pitch: usize,
    rows: &[u8],
    hdr_pq: bool,
) -> Vec<u8> {
    let bpp = kind.bytes_per_pixel();
    let mut raw = Vec::with_capacity((width * 3 + 1) * height);
    for y in 0..height {
        raw.push(0);
        for p in rows[y * pitch..][..width * bpp].chunks_exact(bpp) {
            match kind {
                Kind::Rgba8 => raw.extend_from_slice(&p[..3]),
                Kind::Bgra8 => raw.extend([p[2], p[1], p[0]]),
                Kind::Rgb10A2 => {
                    let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                    if hdr_pq {
                        raw.extend([0, 10, 20].map(|shift| pq_to_srgb_u8((v >> shift) & 0x3ff)));
                    } else {
                        raw.extend([0, 10, 20].map(|shift| (((v >> shift) & 0x3ff) >> 2) as u8));
                    }
                }
                Kind::Rgba16f => {
                    let r = half_to_f32(u16::from_le_bytes([p[0], p[1]]));
                    let g = half_to_f32(u16::from_le_bytes([p[2], p[3]]));
                    let b = half_to_f32(u16::from_le_bytes([p[4], p[5]]));
                    raw.extend([linear_to_srgb_u8(r), linear_to_srgb_u8(g), linear_to_srgb_u8(b)]);
                }
            }
        }
    }
    raw
}

/// A PNG of `w * h` pixels of 8-bit RGB from its scanlines `raw` (each row
/// behind its filter byte).
#[cfg(any(windows, test))]
pub(crate) fn encode_png(w: u32, h: u32, raw: &[u8]) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend(w.to_be_bytes());
    header.extend(h.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]); // 8-bit RGB
    chunk(&mut png, b"IHDR", &header);
    let mut compressed = vec![0u8; zlib_rs::compress_bound(raw.len())];
    let (idat, rc) = zlib_rs::compress_slice(&mut compressed, raw, zlib_rs::DeflateConfig::new(3));
    debug_assert_eq!(rc, zlib_rs::ReturnCode::Ok);
    chunk(&mut png, b"IDAT", idat);
    chunk(&mut png, b"IEND", &[]);
    png
}

#[cfg(any(windows, test))]
fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend(kind);
    png.extend(data);
    let crc = crc32(&png[start..]);
    png.extend(crc.to_be_bytes());
}

#[cfg(any(windows, test))]
fn crc32(bytes: &[u8]) -> u32 {
    zlib_rs::crc32::crc32(0, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Requests are served one per frame, in order, and `pending()` tracks the queue.
    #[test]
    fn requests_are_taken_in_order_one_at_a_time() {
        while take().is_some() {}
        assert!(!pending());
        assert_eq!(take(), None);
        request(PathBuf::from("a.png"));
        assert!(pending());
        request(PathBuf::from("b.png"));
        assert!(pending());
        assert_eq!(take(), Some(PathBuf::from("a.png")));
        assert!(pending());
        assert_eq!(take(), Some(PathBuf::from("b.png")));
        assert!(!pending());
        assert_eq!(take(), None);
    }

    /// Each layout comes out as RGB, rows past the width and pitch padding
    /// left out.
    #[test]
    fn pixels_become_rgb_scanlines() {
        let pitch = 12;
        let mut rows = vec![0xee; pitch * 2];
        rows[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        rows[pitch..pitch + 8].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
        assert_eq!(
            filtered_rgb(Kind::Rgba8, 2, 2, pitch, &rows, false),
            [0, 1, 2, 3, 5, 6, 7, 0, 9, 10, 11, 13, 14, 15]
        );
        assert_eq!(
            filtered_rgb(Kind::Bgra8, 2, 1, pitch, &rows, false),
            [0, 3, 2, 1, 7, 6, 5]
        );
        // 10-bit SDR: red 0x3ff, green 0x200, blue 0.
        let v: u32 = 0x3ff | (0x200 << 10);
        assert_eq!(
            filtered_rgb(Kind::Rgb10A2, 1, 1, 4, &v.to_le_bytes(), false),
            [0, 255, 128, 0]
        );
        // 10-bit HDR10 PQ: PQ-decoded + Reinhard tone-mapped to sRGB.
        let pq_scan = filtered_rgb(Kind::Rgb10A2, 1, 1, 4, &v.to_le_bytes(), true);
        assert_eq!(pq_scan[0], 0);
        assert!(pq_scan[1] > 240, "10000-nit peak maps near white: {}", pq_scan[1]);
        assert!(
            pq_scan[2] > 100 && pq_scan[2] < pq_scan[1],
            "mid PQ maps to mid sRGB: {}",
            pq_scan[2]
        );
        assert_eq!(pq_scan[3], 0);

        // 16-bit float (Rgba16f): R=1.0 (0x3c00), G=0.25 (0x3400), B=0.0 (0x0000), A=1.0 (0x3c00).
        let mut f16_pixel = Vec::new();
        for h in [0x3c00u16, 0x3400, 0x0000, 0x3c00] {
            f16_pixel.extend_from_slice(&h.to_le_bytes());
        }
        assert_eq!(
            filtered_rgb(Kind::Rgba16f, 1, 1, 8, &f16_pixel, false),
            [0, 255, 137, 0]
        );
        #[cfg(windows)]
        {
            assert_eq!(Kind::of(DXGI_FORMAT_R16G16B16A16_FLOAT), Some(Kind::Rgba16f));
            assert_eq!(Kind::of(DXGI_FORMAT_UNKNOWN), None);
        }
    }

    /// A PNG's structure: signature, IHDR of the size, a CRC that a
    /// standard CRC-32 check value confirms, and the trailer.
    #[test]
    fn png_files_have_their_structure() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b"IEND"), 0xae42_6082, "the PNG check value");
        let png = encode_png(2, 1, &[0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[16..24], &[0, 0, 0, 2, 0, 0, 0, 1]);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }
}
