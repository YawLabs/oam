//! Byte-exact `.tgz` construction.
//!
//! Tests pin `integrity` strings in lockfiles, so the bytes of a tarball must
//! depend on nothing but its declared contents: not the platform, not the
//! clock, and not the version of a compression library. Both layers are
//! therefore written out by hand:
//!
//! * the tar layer is plain ustar with every variable header field fixed
//!   (owner 0, no owner names, one constant mtime);
//! * the gzip layer frames the tar bytes in *stored* deflate blocks -- valid
//!   gzip that any inflater reads, with no compressor whose output could
//!   drift between releases or backends.
//!
//! The price is that the tarballs are not actually compressed, which is
//! irrelevant at test-fixture sizes.

/// The mtime of every entry: 1985-10-26T08:15:00Z, the constant the npm CLI
/// stamps on the entries of the tarballs it packs.
pub(crate) const ENTRY_MTIME: u64 = 499_162_500;

const BLOCK: usize = 512;
/// Largest value an 11-digit octal size field holds.
const MAX_ENTRY_SIZE: u64 = 0o77_777_777_777;

/// One regular file to store, `path` already carrying its `package/` prefix.
pub(crate) struct Entry<'a> {
    pub(crate) path: &'a str,
    pub(crate) mode: u32,
    pub(crate) data: &'a [u8],
}

/// Build the gzipped tar archive of `entries`, in the order given.
///
/// Fails with the offending path and a static reason when an entry cannot be
/// represented in a ustar header (path too long to split, or contents past
/// the size field).
pub(crate) fn build(entries: &[Entry<'_>]) -> Result<Vec<u8>, (String, &'static str)> {
    let mut tar = Vec::new();
    for entry in entries {
        let header = ustar_header(entry.path, entry.mode, entry.data.len() as u64)
            .map_err(|reason| (entry.path.to_owned(), reason))?;
        tar.extend_from_slice(&header);
        tar.extend_from_slice(entry.data);
        let padding = (BLOCK - entry.data.len() % BLOCK) % BLOCK;
        tar.resize(tar.len() + padding, 0);
    }
    // End of archive: two zero blocks.
    tar.resize(tar.len() + 2 * BLOCK, 0);
    Ok(gzip_stored(&tar))
}

/// Split `path` into ustar's `prefix` (at most 155 bytes) and `name` (at most
/// 100 bytes) fields at a `/`. A path of 100 bytes or fewer needs no prefix.
fn split_path(path: &str) -> Option<(&str, &str)> {
    if path.len() <= 100 {
        return Some(("", path));
    }
    // The longest prefix that still leaves a name that fits; taking the
    // longest is what GNU tar and node-tar do, though any valid split reads
    // back as the same path.
    path.char_indices()
        .filter(|&(index, ch)| ch == '/' && index <= 155)
        .map(|(index, _)| (&path[..index], &path[index + 1..]))
        .rfind(|(_, name)| !name.is_empty() && name.len() <= 100)
}

/// Write `value` as zero-padded octal filling `field` except for a final NUL.
fn octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
}

fn ustar_header(path: &str, mode: u32, size: u64) -> Result<[u8; BLOCK], &'static str> {
    let (prefix, name) = split_path(path).ok_or(
        "too long for a ustar header (the name must fit 100 bytes after a prefix of at most 155)",
    )?;
    if size > MAX_ENTRY_SIZE {
        return Err("contents are larger than a ustar size field can state");
    }
    let mut header = [0u8; BLOCK];
    header[..name.len()].copy_from_slice(name.as_bytes());
    octal(&mut header[100..108], u64::from(mode & 0o7777));
    octal(&mut header[108..116], 0); // uid
    octal(&mut header[116..124], 0); // gid
    octal(&mut header[124..136], size);
    octal(&mut header[136..148], ENTRY_MTIME);
    header[156] = b'0'; // regular file
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    // uname and gname stay empty: owner names are host state.
    octal(&mut header[329..337], 0); // devmajor
    octal(&mut header[337..345], 0); // devminor
    header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    // The checksum is the byte sum of the header with the checksum field
    // itself read as eight spaces, stored as six octal digits, NUL, space.
    header[148..156].fill(b' ');
    let sum: u64 = header.iter().map(|&byte| u64::from(byte)).sum();
    octal(&mut header[148..155], sum);
    header[155] = b' ';
    Ok(header)
}

/// Frame `data` as a gzip member made only of stored (uncompressed) deflate
/// blocks. Header fields that would vary are fixed: mtime 0, no name, and the
/// "unknown" operating-system byte.
pub(crate) fn gzip_stored(data: &[u8]) -> Vec<u8> {
    const MAX_STORED: usize = 0xffff;
    let mut out = Vec::with_capacity(data.len() + data.len() / MAX_STORED * 5 + 32);
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);
    let mut chunks = data.chunks(MAX_STORED).peekable();
    if chunks.peek().is_none() {
        // An empty stream is still one (final, empty) block.
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    }
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        // Chunks are at most 0xffff bytes, so the length fits the field.
        let len = chunk.len() as u16;
        out.push(u8::from(last)); // BFINAL in bit 0, BTYPE 00 = stored
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    let mut crc = flate2::Crc::new();
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    // ISIZE is the input length modulo 2^32, by definition.
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    #[test]
    fn stored_gzip_round_trips_at_every_block_boundary() {
        for len in [0usize, 1, 0xfffe, 0xffff, 0x1_0000, 0x1_ffff, 0x2_0001] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            assert_eq!(gunzip(&gzip_stored(&data)), data, "length {len}");
        }
    }

    #[test]
    fn stored_gzip_header_has_no_host_state() {
        let bytes = gzip_stored(b"x");
        assert_eq!(&bytes[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]);
    }

    #[test]
    fn short_paths_need_no_prefix_and_long_ones_split_at_a_slash() {
        assert_eq!(split_path("package/a.js"), Some(("", "package/a.js")));
        let exactly_100 = format!("package/{}", "a".repeat(92));
        assert_eq!(split_path(&exactly_100), Some(("", exactly_100.as_str())));

        let long = format!("package/{}/{}", "d".repeat(120), "f".repeat(60));
        let (prefix, name) = split_path(&long).unwrap();
        assert_eq!(prefix, format!("package/{}", "d".repeat(120)));
        assert_eq!(name, "f".repeat(60));
    }

    #[test]
    fn a_path_no_split_can_hold_is_refused() {
        // One 101-byte segment: no slash leaves a name of 100 bytes or fewer.
        let unsplittable = format!("package/{}", "a".repeat(101));
        assert_eq!(split_path(&unsplittable), None);
        let err = build(&[Entry {
            path: &unsplittable,
            mode: 0o644,
            data: b"",
        }])
        .unwrap_err();
        assert_eq!(err.0, unsplittable);
        assert!(err.1.contains("too long"), "{}", err.1);
    }

    #[test]
    fn header_fields_are_fixed_and_the_checksum_verifies() {
        let header = ustar_header("package/index.js", 0o755, 5).unwrap();
        assert_eq!(&header[100..108], b"0000755\0");
        assert_eq!(&header[108..116], b"0000000\0");
        assert_eq!(&header[124..136], b"00000000005\0");
        assert_eq!(
            u64::from_str_radix(std::str::from_utf8(&header[136..147]).unwrap(), 8).unwrap(),
            ENTRY_MTIME
        );
        assert_eq!(&header[257..265], b"ustar\x0000");
        assert!(header[265..329].iter().all(|&b| b == 0), "owner names set");

        let stored =
            u64::from_str_radix(std::str::from_utf8(&header[148..154]).unwrap(), 8).unwrap();
        let mut blanked = header;
        blanked[148..156].fill(b' ');
        let sum: u64 = blanked.iter().map(|&b| u64::from(b)).sum();
        assert_eq!(stored, sum);
    }
}
