//! Startup hardware & driver health advisor for `victory`.
//!
//! Checks (read-only, sub-millisecond, no admin required):
//! 1. Whether an NVIDIA GPU still has the default 512 MiB shader heap (`0x001ABC0F`),
//!    which can cause `0x887A0005` Device Lost crashes.
//! 2. Whether desktop RAM is running below its SMBIOS rated speed (XMP/EXPO off).
//! 3. Whether Windows Hardware-Accelerated GPU Scheduling (HAGS) is explicitly
//!    disabled on an RTX 40/50 GPU, which blocks NVIDIA DLSS Frame Generation.
//!
//! Set `VICTORY_NO_ADVISOR=1` to silence.

#[cfg(windows)]
pub fn check(heap: Option<Option<u32>>, own_exe: Option<&std::path::Path>) {
    if std::env::var("VICTORY_NO_ADVISOR").is_ok_and(|v| v.trim() == "1") {
        return;
    }

    // 1. NVIDIA shader heap check
    if let Some(heap_mb) = heap
        && heap_mb.is_none_or(|mb| mb < 1024)
    {
        eprintln!("{}", victory_core::i18n::text("advisor.nv_heap_warn"));
        eprintln!("{}", heap_fix_for(own_exe));
    }

    // 2. SMBIOS Type 17 RAM speed vs rated speed check (XMP/EXPO off detection)
    if let Some((configured, rated)) = check_ram_below_rated() {
        eprintln!("{}", victory_core::i18n::format("advisor.ram_below_rated", &[&configured, &rated]));
    }

    // 3. Windows Hardware-Accelerated GPU Scheduling (HAGS) check on RTX 40/50
    if matches!(
        victory_hle::mfg::arch(),
        victory_hle::mfg::Arch::Ada | victory_hle::mfg::Arch::Blackwell
    ) && victory_hle::tdr::hags_disabled()
    {
        let msg = "Advisor: Windows Hardware-Accelerated GPU Scheduling (HAGS) is OFF. \
                   NVIDIA DLSS Frame Generation requires HAGS enabled in Windows Settings -> \
                   System -> Display -> Graphics -> Default graphics settings (reboot required).";
        tracing::warn!(hw_sch = ?victory_hle::tdr::hw_sch_mode(), "{msg}");
        eprintln!("{msg}");
    }
}

/// Resolves the executable path for [`nv_heap_fix`], preferring `own_exe`
/// captured before `VICTORY_HOST_NAME` masks `std::env::current_exe()`.
#[cfg(any(windows, test))]
pub(crate) fn heap_fix_for(own_exe: Option<&std::path::Path>) -> String {
    let fallback;
    let exe = match own_exe {
        Some(path) => Some(path),
        None => {
            fallback = std::env::current_exe().ok();
            fallback.as_deref()
        }
    };
    nv_heap_fix(exe)
}

/// The shader heap fix with this `victory.exe` named in full. An administrator
/// PowerShell starts in `System32`, where a bare `victory.exe` is not found.
#[cfg(any(windows, test))]
fn nv_heap_fix(exe: Option<&std::path::Path>) -> String {
    let exe = exe.map_or_else(|| "victory.exe".to_owned(), |path| path.display().to_string());
    victory_core::i18n::format("advisor.nv_heap_fix", &[&nv_heap_command(&exe)])
}

/// `nv-profile --mb 2048` for `exe`: the bare path when it needs no quoting,
/// which runs in cmd.exe and PowerShell alike; otherwise a PowerShell call
/// with the path as a literal single-quoted string (quotes doubled), so `$`
/// and backticks in a folder name are not expanded.
#[cfg(any(windows, test))]
fn nv_heap_command(exe: &str) -> String {
    let bare = exe
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '\\' | ':' | '.' | '_' | '-'));
    if bare {
        return format!("{exe} nv-profile --mb 2048");
    }
    let mut quoted = String::with_capacity(exe.len() + 2);
    for c in exe.chars() {
        // PowerShell also reads the typographic single quotes as quotes.
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    format!("& '{quoted}' nv-profile --mb 2048")
}

#[cfg(not(windows))]
pub fn check(_heap: Option<Option<u32>>, _own_exe: Option<&std::path::Path>) {}

/// Reads SMBIOS Type 17 (Memory Device) tables via `GetSystemFirmwareTable('RSMB', 0)`.
/// Returns `Some((configured_mts, rated_mts))` if any populated DIMM is running
/// meaningfully below its rated speed (e.g., 2133 vs 3200 MT/s).
#[cfg(windows)]
fn check_ram_below_rated() -> Option<(u16, u16)> {
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    unsafe extern "system" {
        fn GetSystemFirmwareTable(
            provider: u32,
            id: u32,
            buf: *mut u8,
            size: u32,
        ) -> u32;
    }
    let size = unsafe { GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0) };
    if !(16..=4 * 1024 * 1024).contains(&size) {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let got = unsafe { GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr(), size) };
    if got < 16 || got > size {
        return None;
    }
    // RawSMBIOSData header is 8 bytes; table data starts at offset 8.
    parse_smbios_ram_below_rated(&buf[8..got as usize])
}

/// The speed (MT/s) a stick's part number says it is made for, where the maker writes it
/// there: G.Skill `F5-6000J3038F16G`, Corsair `CMK32GX4M2E3200C16`, TeamGroup
/// `FF3D516G6000HC38A`, Kingston Fury `KF560C36BBE-16` (gen, then hundreds), Crucial
/// Ballistix `BL2K8G36C16U4B` (hundreds before the CAS latency).
fn part_speed(part: &str) -> Option<u32> {
    let p = part.to_ascii_uppercase();
    let b = p.as_bytes();
    let plausible = |v: u32| (2400..=10000).contains(&v);
    let digits = |from: usize, n: usize| -> Option<u32> {
        let d = b.get(from..from + n)?;
        d.iter()
            .all(u8::is_ascii_digit)
            .then(|| d.iter().fold(0u32, |a, &c| a * 10 + u32::from(c - b'0')))
    };
    let hundreds = |v: u32| match v {
        26 => 2666,
        29 => 2933,
        34 => 3466,
        v => v * 100,
    };
    let mut best = None::<u32>;
    let mut take = |v: u32| {
        if plausible(v) {
            best = Some(best.map_or(v, |b| b.max(v)));
        }
    };
    // Four digits standing alone (not part of a longer number).
    for i in 0..b.len() {
        let alone = (i == 0 || !b[i - 1].is_ascii_digit())
            && b.get(i + 4).is_none_or(|c| !c.is_ascii_digit());
        if alone
            && let Some(v) = digits(i, 4)
            && (v % 100 == 0 || matches!(v, 2666 | 2933 | 3466 | 4266))
        {
            take(v);
        }
    }
    // Kingston Fury: KF + gen (4 or 5) + two digits.
    if let Some(at) = p.find("KF")
        && matches!(b.get(at + 2), Some(b'4' | b'5'))
        && let Some(v) = digits(at + 3, 2)
        && b.get(at + 5).is_none_or(|c| !c.is_ascii_digit())
    {
        take(hundreds(v));
    }
    // Crucial Ballistix: two digits, then C and the latency (BL...G36C16...).
    if p.starts_with("BL") {
        for i in 1..b.len() {
            if b[i - 1] == b'G'
                && let Some(v) = digits(i, 2)
                && b.get(i + 2) == Some(&b'C')
                && digits(i + 3, 2).is_some()
            {
                take(hundreds(v));
            }
        }
    }
    best
}

/// Parses raw SMBIOS table bytes (after the 8-byte `RawSMBIOSData` header)
/// for Type 17 (Memory Device) entries running meaningfully below their rated
/// speed (or XMP/EXPO kit speed parsed from the Part Number string).
fn parse_smbios_ram_below_rated(data: &[u8]) -> Option<(u16, u16)> {
    let mut i = 0usize;
    let mut worst: Option<(u16, u16)> = None;
    while i + 4 <= data.len() {
        let kind = data[i];
        let len = data[i + 1] as usize;
        if len < 4 || i + len > data.len() {
            break;
        }
        // Advance past formatted area + double-NUL string section.
        let mut j = i + len;
        let mut terminated = false;
        while j + 1 < data.len() {
            if data[j] == 0 && data[j + 1] == 0 {
                terminated = true;
                break;
            }
            j += 1;
        }
        let str_end = if terminated { j } else { data.len() };
        let strings = &data[i + len..str_end];

        // SMBIOS Type 17: Memory Device
        // Offset 0x0C: Size (u16; 0 = empty slot, 0xFFFF = unknown)
        // Offset 0x0E: Form Factor (0x09 DIMM; 0x0A..=0x0D non-desktop/SO-DIMM)
        // Offset 0x12: Memory Type (0x1D/0x1E/0x23 mobile LPDDR)
        // Offset 0x15: Speed (rated MT/s, u16; 0xFFFF -> SMBIOS 3.3 u32 at 0x54)
        // Offset 0x1A: Part Number string index (1-based)
        // Offset 0x20: Configured Memory Speed (MT/s, u16; 0xFFFF -> SMBIOS 3.3 u32 at 0x58)
        if kind == 17 && len >= 0x22 {
            let s = &data[i..i + len];
            let word = |at: usize| u16::from_le_bytes([s[at], s[at + 1]]);
            let dword = |at: usize| u32::from_le_bytes([s[at], s[at + 1], s[at + 2], s[at + 3]]);
            let mem_size = word(0x0C);
            let form = s[0x0E];
            let mem_type = s[0x12];
            let non_desktop = matches!(form, 0x0A..=0x0D);
            let mobile_lpddr = matches!(mem_type, 0x1D | 0x1E | 0x23);
            if mem_size != 0 && mem_size != 0xFFFF && !non_desktop && !mobile_lpddr {
                let raw_rated = word(0x15);
                let mut rated: u32 = if raw_rated == 0xFFFF && len >= 0x58 {
                    dword(0x54)
                } else {
                    u32::from(raw_rated)
                };
                let raw_configured = word(0x20);
                let configured: u32 = if raw_configured == 0xFFFF && len >= 0x5C {
                    dword(0x58)
                } else {
                    u32::from(raw_configured)
                };
                let part = match s[0x1A] {
                    0 => String::new(),
                    n => strings
                        .split(|&b| b == 0)
                        .nth(usize::from(n) - 1)
                        .map(|b| String::from_utf8_lossy(b).trim().to_owned())
                        .unwrap_or_default(),
                };
                if !part.is_empty() {
                    rated = rated.max(part_speed(&part).unwrap_or(0));
                }
                if (2400..20000).contains(&rated)
                    && (1600..=u32::from(u16::MAX)).contains(&configured)
                    && configured.saturating_add(200) < rated
                {
                    let (c, r) = (configured as u16, rated as u16);
                    worst = Some(match worst {
                        Some((wc, wr)) if wc <= c => (wc, wr),
                        _ => (c, r),
                    });
                }
            }
        }
        if !terminated || kind == 127 {
            break;
        }
        i = j + 2;
    }
    worst
}

#[cfg(test)]
mod tests {
    use super::{parse_smbios_ram_below_rated, part_speed};

    use super::nv_heap_command;

    #[test]
    fn heap_command_is_the_bare_path_when_no_quoting_is_needed() {
        assert_eq!(
            nv_heap_command(r"D:\Games\VIctory\bin\victory.exe"),
            r"D:\Games\VIctory\bin\victory.exe nv-profile --mb 2048"
        );
    }

    #[test]
    fn heap_command_single_quotes_a_path_with_a_space() {
        assert_eq!(
            nv_heap_command(r"C:\Games\My VIctory\VIctory\bin\victory.exe"),
            r"& 'C:\Games\My VIctory\VIctory\bin\victory.exe' nv-profile --mb 2048"
        );
    }

    #[test]
    fn heap_command_keeps_dollar_literal_and_doubles_single_quotes() {
        assert_eq!(
            nv_heap_command(r"D:\$old\O'Neil\victory.exe"),
            r"& 'D:\$old\O''Neil\victory.exe' nv-profile --mb 2048"
        );
        assert_eq!(
            nv_heap_command("D:\\a`b\\O\u{2019}s\\victory.exe"),
            "& 'D:\\a`b\\O\u{2019}\u{2019}s\\victory.exe' nv-profile --mb 2048"
        );
    }

    #[test]
    fn heap_fix_without_a_path_still_gives_a_command() {
        assert!(super::nv_heap_fix(None).ends_with("victory.exe nv-profile --mb 2048"));
    }

    #[test]
    fn heap_fix_for_prefers_pre_alias_path() {
        let own = std::path::Path::new(r"D:\Games\VIctory\bin\victory.exe");
        let cmd = super::heap_fix_for(Some(own));
        assert!(cmd.ends_with(r"D:\Games\VIctory\bin\victory.exe nv-profile --mb 2048"), "{cmd}");
    }

    fn type17(mem_size: u16, rated: u16, configured: u16, strings: &[u8]) -> Vec<u8> {
        let mut t = vec![0u8; 0x28];
        t[0] = 17;
        t[1] = t.len() as u8;
        t[0x0C..0x0E].copy_from_slice(&mem_size.to_le_bytes());
        t[0x15..0x17].copy_from_slice(&rated.to_le_bytes());
        t[0x20..0x22].copy_from_slice(&configured.to_le_bytes());
        if strings.is_empty() {
            t.extend_from_slice(&[0, 0]);
        } else {
            t.extend_from_slice(strings);
            t.push(0);
        }
        t
    }

    fn type17_ext(
        mem_size: u16,
        form: u8,
        mem_type: u8,
        rated: u32,
        configured: u32,
        part_idx: u8,
        strings: &[u8],
    ) -> Vec<u8> {
        let mut t = vec![0u8; 0x5C];
        t[0] = 17;
        t[1] = t.len() as u8;
        t[0x0C..0x0E].copy_from_slice(&mem_size.to_le_bytes());
        t[0x0E] = form;
        t[0x12] = mem_type;
        t[0x1A] = part_idx;
        if let Ok(r) = u16::try_from(rated) {
            t[0x15..0x17].copy_from_slice(&r.to_le_bytes());
        } else {
            t[0x15..0x17].copy_from_slice(&0xFFFFu16.to_le_bytes());
            t[0x54..0x58].copy_from_slice(&rated.to_le_bytes());
        }
        if let Ok(c) = u16::try_from(configured) {
            t[0x20..0x22].copy_from_slice(&c.to_le_bytes());
        } else {
            t[0x20..0x22].copy_from_slice(&0xFFFFu16.to_le_bytes());
            t[0x58..0x5C].copy_from_slice(&configured.to_le_bytes());
        }
        if strings.is_empty() {
            t.extend_from_slice(&[0, 0]);
        } else {
            t.extend_from_slice(strings);
            t.push(0);
        }
        t
    }

    #[test]
    fn part_numbers_say_their_speed() {
        assert_eq!(part_speed("F5-6000J3038F16G"), Some(6000));
        assert_eq!(part_speed("F4-3600C16-16GTZNC"), Some(3600));
        assert_eq!(part_speed("CMK32GX4M2E3200C16"), Some(3200));
        assert_eq!(part_speed("CMH32GX5M2B6000C30"), Some(6000));
        assert_eq!(part_speed("FF3D516G6000HC38ABK"), Some(6000));
        assert_eq!(part_speed("KF560C36BBE-16"), Some(6000));
        assert_eq!(part_speed("KF432C16BB/8"), Some(3200));
        assert_eq!(part_speed("KF426C16BB/8"), Some(2666));
        assert_eq!(part_speed("BL2K8G36C16U4B"), Some(3600));
        // No speed in it: Samsung, SK hynix, Micron OEM sticks, Kingston ValueRAM.
        assert_eq!(part_speed("M378A2K43EB1-CWE"), None);
        assert_eq!(part_speed("HMCG88AGBUA081N"), None);
        assert_eq!(part_speed("MTC8C1084S1UC48BA1"), None);
        assert_eq!(part_speed("KVR32N22S8/8"), None);
        assert_eq!(part_speed(""), None);
    }

    #[test]
    fn detects_xmp_off_via_part_number_and_extended_fields() {
        // Firmware reports JEDEC 4800 as both rated and configured, but part number says 6000.
        let xmp_off = type17_ext(16384, 0x09, 0x22, 4800, 4800, 2, b"DIMM_A1\0F5-6000J3038F16G\0");
        assert_eq!(parse_smbios_ram_below_rated(&xmp_off), Some((4800, 6000)));

        // Extended SMBIOS 3.3 speed fields (0xFFFF -> u32 at 0x54 / 0x58).
        let mut ext = type17_ext(16384, 0x09, 0x22, 0x1_0000, 4800, 1, b"CMH32GX5M2B6000C30\0");
        // Overwrite extended rated speed to 6000 via 0xFFFF sentinel.
        ext[0x15..0x17].copy_from_slice(&0xFFFFu16.to_le_bytes());
        ext[0x54..0x58].copy_from_slice(&6000u32.to_le_bytes());
        assert_eq!(parse_smbios_ram_below_rated(&ext), Some((4800, 6000)));
    }

    #[test]
    fn skips_non_desktop_form_factors_and_mobile_lpddr() {
        // SO-DIMM (0x0D) and soldered row-of-chips (0x0B) are skipped.
        assert_eq!(
            parse_smbios_ram_below_rated(&type17_ext(16384, 0x0D, 0x22, 4800, 4800, 1, b"KF560S40IB-16\0")),
            None
        );
        assert_eq!(
            parse_smbios_ram_below_rated(&type17_ext(16384, 0x0B, 0x22, 6000, 4800, 0, &[])),
            None
        );
        // Mobile LPDDR3 (0x1D), LPDDR4 (0x1E), LPDDR5 (0x23) are skipped even with DIMM form.
        for lpddr in [0x1D, 0x1E, 0x23] {
            assert_eq!(
                parse_smbios_ram_below_rated(&type17_ext(16384, 0x09, lpddr, 6400, 4800, 0, &[])),
                None
            );
        }
    }

    #[test]
    fn detects_xmp_off_and_picks_slowest_populated_dimm() {
        let mut table = Vec::new();
        // Type 0 header with a string section before Type 17 entries.
        table.extend_from_slice(&[0, 8, 0, 0, 0, 0, 0, 0]);
        table.extend_from_slice(b"BIOS\0\0");
        // Populated DIMM at rated speed (3200/3200): no warning.
        table.extend_from_slice(&type17(16384, 3200, 3200, b"DIMM_A1\0"));
        assert_eq!(parse_smbios_ram_below_rated(&table), None);

        // Add two underclocked DIMMs: 2666/3600 and 2133/3200 -> reports slowest (2133, 3200).
        table.extend_from_slice(&type17(16384, 3600, 2666, b"DIMM_A2\0"));
        table.extend_from_slice(&type17(16384, 3200, 2133, b"DIMM_B2\0"));
        assert_eq!(parse_smbios_ram_below_rated(&table), Some((2133, 3200)));
    }

    #[test]
    fn ignores_empty_and_unknown_size_slots() {
        let mut table = Vec::new();
        table.extend_from_slice(&type17(0, 3200, 2133, &[]));
        table.extend_from_slice(&type17(0xFFFF, 3200, 2133, &[]));
        assert_eq!(parse_smbios_ram_below_rated(&table), None);
    }

    #[test]
    fn ignores_out_of_range_configured_speeds_without_overflowing() {
        for configured in [u16::MAX - 100, u16::MAX] {
            let table = type17(16384, 3200, configured, &[]);
            assert_eq!(parse_smbios_ram_below_rated(&table), None);
        }
    }

    #[test]
    fn handles_truncated_and_malformed_tables_without_panicking() {
        assert_eq!(parse_smbios_ram_below_rated(&[]), None);
        assert_eq!(parse_smbios_ram_below_rated(&[17, 2, 0, 0]), None);
        assert_eq!(parse_smbios_ram_below_rated(&[17, 0x28, 0, 0, 0, 0]), None);
        // Valid Type 17 header without double-NUL terminator terminates cleanly.
        let mut unterminated = type17(16384, 3200, 2133, &[]);
        unterminated.pop();
        assert_eq!(parse_smbios_ram_below_rated(&unterminated), Some((2133, 3200)));
    }
}
