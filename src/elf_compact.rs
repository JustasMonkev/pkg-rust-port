//! Removal of zero-filled file padding between ELF `PT_LOAD` segments.
//!
//! Linkers align the *file offset* of a loadable segment to the segment's
//! `p_align`, which can be much larger than a page. The pkg-fetch Node 22
//! linux-x64 base binary, for example, places its 2 MiB-aligned `lpstub`
//! segment (used by `--use-largepages`) at file offset `0x2c00000`, leaving
//! 1,475,356 zero bytes between the end of `.text` and that segment. Those
//! bytes are never mapped by any segment, so they are dead weight in every
//! produced executable.
//!
//! The kernel only requires `p_offset ≡ p_vaddr (mod page size)` to `mmap` a
//! segment, so the padding can be cut in whole pages: every later segment,
//! section and the section header table move down by the same page multiple,
//! while all virtual addresses stay untouched. The mapped process image is
//! therefore byte-identical to the original's (only the `p_offset` /
//! `p_align` fields of the program headers differ), which keeps the change
//! runtime-equivalent.
//!
//! The transformation is deliberately conservative: it only handles
//! little-endian ELF64 `ET_EXEC` images (no load bias, so `p_align` is never
//! used to place the image), only cuts ranges that are all zero and covered by
//! no segment, section or header table, and returns the input unchanged when
//! anything looks unusual.

const ELF_HEADER_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;
const SHDR_SIZE: usize = 64;
const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const SHT_NOBITS: u32 = 8;

/// Page granularity used for cuts on architectures that may run with 64 KiB
/// pages (for example aarch64 and ppc64le kernels).
const LARGE_PAGE: u64 = 0x1_0000;
/// x86-64 Linux always uses 4 KiB base pages.
const X86_64_PAGE: u64 = 0x1000;

/// Remove whole pages of zero padding between `PT_LOAD` segments.
///
/// Returns the image unchanged when it is not a supported ELF executable or
/// when no removable padding exists.
pub(crate) fn compact_load_padding(mut image: Vec<u8>) -> Vec<u8> {
    // Every successful cut removes one gap between two consecutive loadable
    // segments, so the number of cuts is bounded by the program header count.
    for _ in 0..u16::MAX {
        let Some(layout) = Layout::parse(&image) else {
            break;
        };
        let Some(cut) = layout.largest_cut(&image) else {
            break;
        };
        if !layout.apply(&mut image, cut) {
            break;
        }
    }
    image
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cut {
    /// First removed byte (page aligned).
    start: u64,
    /// One past the last removed byte (page aligned).
    end: u64,
}

impl Cut {
    fn len(self) -> u64 {
        self.end - self.start
    }
}

struct ProgramHeader {
    at: usize,
    p_type: u32,
    offset: u64,
    vaddr: u64,
    filesz: u64,
    align: u64,
}

struct SectionHeader {
    at: usize,
    sh_type: u32,
    offset: u64,
    size: u64,
}

struct Layout {
    page: u64,
    phoff: u64,
    shoff: u64,
    phdrs: Vec<ProgramHeader>,
    shdrs: Vec<SectionHeader>,
}

fn read_u16(image: &[u8], at: usize) -> Option<u16> {
    let bytes = image.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes(bytes.try_into().ok()?))
}

fn read_u32(image: &[u8], at: usize) -> Option<u32> {
    let bytes = image.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_u64(image: &[u8], at: usize) -> Option<u64> {
    let bytes = image.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn write_u64(image: &mut [u8], at: usize, value: u64) -> bool {
    match at.checked_add(8).and_then(|end| image.get_mut(at..end)) {
        Some(target) => {
            target.copy_from_slice(&value.to_le_bytes());
            true
        }
        None => false,
    }
}

fn round_up(value: u64, page: u64) -> Option<u64> {
    Some(value.checked_add(page - 1)? / page * page)
}

impl Layout {
    fn parse(image: &[u8]) -> Option<Self> {
        if image.len() < ELF_HEADER_SIZE
            || image.get(..4) != Some(b"\x7fELF".as_slice())
            || image.get(4) != Some(&2)
            || image.get(5) != Some(&1)
            || read_u16(image, 16)? != ET_EXEC
        {
            return None;
        }
        let page = if read_u16(image, 18)? == EM_X86_64 {
            X86_64_PAGE
        } else {
            LARGE_PAGE
        };
        let phoff = read_u64(image, 0x20)?;
        let shoff = read_u64(image, 0x28)?;
        let phentsize = usize::from(read_u16(image, 0x36)?);
        let phnum = usize::from(read_u16(image, 0x38)?);
        let shentsize = usize::from(read_u16(image, 0x3A)?);
        let shnum = usize::from(read_u16(image, 0x3C)?);
        if phentsize != PHDR_SIZE || phnum == 0 || (shnum != 0 && shentsize != SHDR_SIZE) {
            return None;
        }
        // Extended numbering (e_phnum == PN_XNUM, e_shnum stored in section 0)
        // is not supported.
        if phnum == 0xFFFF || (shoff != 0 && shnum == 0) {
            return None;
        }
        let file_len = image.len() as u64;

        let mut phdrs = Vec::with_capacity(phnum);
        for index in 0..phnum {
            let at = usize::try_from(phoff)
                .ok()?
                .checked_add(index * PHDR_SIZE)?;
            let header = ProgramHeader {
                at,
                p_type: read_u32(image, at)?,
                offset: read_u64(image, at + 8)?,
                vaddr: read_u64(image, at + 16)?,
                filesz: read_u64(image, at + 32)?,
                align: read_u64(image, at + 48)?,
            };
            if header.offset.checked_add(header.filesz)? > file_len
                || (header.align > 1 && !header.align.is_power_of_two())
            {
                return None;
            }
            // Every loadable segment must already be mappable with the page
            // size chosen above; cuts are page multiples, so this is preserved.
            if header.p_type == PT_LOAD
                && !header
                    .vaddr
                    .wrapping_sub(header.offset)
                    .is_multiple_of(page)
            {
                return None;
            }
            phdrs.push(header);
        }

        let mut shdrs = Vec::with_capacity(shnum);
        for index in 0..shnum {
            let at = usize::try_from(shoff)
                .ok()?
                .checked_add(index * SHDR_SIZE)?;
            let header = SectionHeader {
                at,
                sh_type: read_u32(image, at + 4)?,
                offset: read_u64(image, at + 0x18)?,
                size: read_u64(image, at + 0x20)?,
            };
            if header.sh_type != SHT_NOBITS && header.offset.checked_add(header.size)? > file_len {
                return None;
            }
            shdrs.push(header);
        }

        Some(Self {
            page,
            phoff,
            shoff,
            phdrs,
            shdrs,
        })
    }

    /// File ranges whose bytes must be preserved.
    fn extents(&self) -> Vec<(u64, u64)> {
        let mut extents = vec![(0, ELF_HEADER_SIZE as u64)];
        extents.push((
            self.phoff,
            self.phoff + (self.phdrs.len() * PHDR_SIZE) as u64,
        ));
        if !self.shdrs.is_empty() {
            extents.push((
                self.shoff,
                self.shoff + (self.shdrs.len() * SHDR_SIZE) as u64,
            ));
        }
        extents.extend(
            self.phdrs
                .iter()
                .map(|header| (header.offset, header.offset + header.filesz)),
        );
        extents.extend(
            self.shdrs
                .iter()
                .filter(|header| header.sh_type != SHT_NOBITS)
                .map(|header| (header.offset, header.offset + header.size)),
        );
        extents
    }

    /// Find the largest all-zero, page-aligned range that sits between two
    /// loadable segments and is touched by no header, segment or section.
    fn largest_cut(&self, image: &[u8]) -> Option<Cut> {
        let extents = self.extents();
        let mut best: Option<Cut> = None;
        for next in self.phdrs.iter().filter(|header| header.p_type == PT_LOAD) {
            // The page that maps the start of `next` must survive intact.
            let end = next.offset / self.page * self.page;
            let mut covered_end = 0_u64;
            for &(start, stop) in &extents {
                if start < end {
                    covered_end = covered_end.max(stop);
                }
            }
            let start = round_up(covered_end, self.page)?;
            if start >= end {
                continue;
            }
            let cut = Cut { start, end };
            // Zero-length or file-less entries (for example NOBITS sections
            // or empty segments) must not point inside the removed range.
            let points_inside = |offset: u64| offset > cut.start && offset < cut.end;
            if self.phdrs.iter().any(|header| points_inside(header.offset))
                || self.shdrs.iter().any(|header| points_inside(header.offset))
            {
                continue;
            }
            let bytes = image.get(usize::try_from(start).ok()?..usize::try_from(end).ok()?)?;
            if bytes.iter().any(|&byte| byte != 0) {
                continue;
            }
            if best.is_none_or(|current| cut.len() > current.len()) {
                best = Some(cut);
            }
        }
        best
    }

    /// Remove `cut` from `image`, moving later headers' offsets down.
    fn apply(&self, image: &mut Vec<u8>, cut: Cut) -> bool {
        let shift = cut.len();
        let moved = |offset: u64| {
            if offset >= cut.end {
                offset - shift
            } else {
                offset
            }
        };
        let mut patches: Vec<(usize, u64)> = Vec::new();
        for header in &self.phdrs {
            if header.offset < cut.end {
                continue;
            }
            let offset = header.offset - shift;
            patches.push((header.at + 8, offset));
            // Keep `p_offset ≡ p_vaddr (mod p_align)` true as the ELF spec
            // requires, lowering the alignment to the largest power of two
            // that still holds (never below the page size, which the shift
            // preserves). ET_EXEC images are mapped at their fixed addresses,
            // so the kernel does not use `p_align` for placement.
            if header.align > 1 {
                let mut align = header.align;
                while align > self.page && !header.vaddr.wrapping_sub(offset).is_multiple_of(align)
                {
                    align /= 2;
                }
                if !header.vaddr.wrapping_sub(offset).is_multiple_of(align) {
                    return false;
                }
                patches.push((header.at + 48, align));
            }
        }
        for header in &self.shdrs {
            if header.offset >= cut.end {
                patches.push((header.at + 0x18, header.offset - shift));
            }
        }
        // Header tables themselves may move too; their entries were located
        // using the old table offsets, so translate those positions.
        let translate = |at: usize| -> Option<usize> {
            let at = at as u64;
            if at >= cut.end {
                usize::try_from(at - shift).ok()
            } else if at + 8 <= cut.start {
                usize::try_from(at).ok()
            } else {
                None
            }
        };
        let (Ok(start), Ok(end)) = (usize::try_from(cut.start), usize::try_from(cut.end)) else {
            return false;
        };
        let new_phoff = moved(self.phoff);
        let new_shoff = if self.shdrs.is_empty() {
            self.shoff
        } else {
            moved(self.shoff)
        };
        let mut translated = Vec::with_capacity(patches.len());
        for (at, value) in patches {
            let Some(at) = translate(at) else {
                return false;
            };
            translated.push((at, value));
        }
        image.drain(start..end);
        let mut ok = write_u64(image, 0x20, new_phoff) && write_u64(image, 0x28, new_shoff);
        for (at, value) in translated {
            ok &= write_u64(image, at, value);
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::{EM_X86_64, ET_EXEC, PHDR_SIZE, PT_LOAD, SHDR_SIZE, SHT_NOBITS};

    use super::compact_load_padding;

    struct Segment {
        p_type: u32,
        offset: u64,
        vaddr: u64,
        filesz: u64,
        memsz: u64,
        align: u64,
    }

    struct Section {
        sh_type: u32,
        offset: u64,
        size: u64,
    }

    fn put_u16(image: &mut [u8], at: usize, value: u16) {
        image[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(image: &mut [u8], at: usize, value: u32) {
        image[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u64(image: &mut [u8], at: usize, value: u64) {
        image[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn get_u64(image: &[u8], at: usize) -> u64 {
        let mut bytes = [0_u8; 8];
        bytes.copy_from_slice(&image[at..at + 8]);
        u64::from_le_bytes(bytes)
    }

    /// Build an ELF64 LE image with the given segments and sections. Segment
    /// and section bytes are filled with a non-zero pattern derived from
    /// their file offset; the section header table goes at `shoff`.
    fn elf(
        machine: u16,
        e_type: u16,
        len: usize,
        segments: &[Segment],
        sections: &[Section],
        shoff: u64,
    ) -> Vec<u8> {
        let mut image = vec![0_u8; len];
        for segment in segments.iter().filter(|segment| segment.offset != 0) {
            for at in segment.offset..segment.offset + segment.filesz {
                image[at as usize] = (at % 251) as u8 + 1;
            }
        }
        for section in sections
            .iter()
            .filter(|section| section.sh_type != SHT_NOBITS)
        {
            for at in section.offset..section.offset + section.size {
                image[at as usize] = (at % 251) as u8 + 1;
            }
        }
        image[..4].copy_from_slice(b"\x7fELF");
        image[4] = 2;
        image[5] = 1;
        image[6] = 1;
        put_u16(&mut image, 16, e_type);
        put_u16(&mut image, 18, machine);
        put_u64(&mut image, 0x20, 64);
        put_u64(
            &mut image,
            0x28,
            if sections.is_empty() { 0 } else { shoff },
        );
        put_u16(&mut image, 0x36, PHDR_SIZE as u16);
        put_u16(&mut image, 0x38, segments.len() as u16);
        put_u16(&mut image, 0x3A, SHDR_SIZE as u16);
        put_u16(&mut image, 0x3C, sections.len() as u16);
        for (index, segment) in segments.iter().enumerate() {
            let at = 64 + index * PHDR_SIZE;
            put_u32(&mut image, at, segment.p_type);
            put_u32(&mut image, at + 4, 4);
            put_u64(&mut image, at + 8, segment.offset);
            put_u64(&mut image, at + 16, segment.vaddr);
            put_u64(&mut image, at + 24, segment.vaddr);
            put_u64(&mut image, at + 32, segment.filesz);
            put_u64(&mut image, at + 40, segment.memsz);
            put_u64(&mut image, at + 48, segment.align);
        }
        for (index, section) in sections.iter().enumerate() {
            let at = shoff as usize + index * SHDR_SIZE;
            put_u32(&mut image, at + 4, section.sh_type);
            put_u64(&mut image, at + 0x18, section.offset);
            put_u64(&mut image, at + 0x20, section.size);
        }
        image
    }

    fn load(offset: u64, vaddr: u64, filesz: u64, align: u64) -> Segment {
        Segment {
            p_type: PT_LOAD,
            offset,
            vaddr,
            filesz,
            memsz: filesz,
            align,
        }
    }

    /// Text-like segment, then a 2 MiB-aligned segment far away in the file
    /// with zero padding in between, then a data segment and section headers.
    fn padded_executable(machine: u16, e_type: u16) -> Vec<u8> {
        let segments = [
            load(0, 0x40_0000, 0x1800, 0x1000),
            load(0x20_0000, 0x60_0000, 0x500, 0x20_0000),
            Segment {
                p_type: PT_LOAD,
                offset: 0x20_1000,
                vaddr: 0x60_1000,
                filesz: 0x300,
                memsz: 0x2000,
                align: 0x1000,
            },
        ];
        let sections = [
            Section {
                sh_type: 1,
                offset: 0x1000,
                size: 0x800,
            },
            Section {
                sh_type: 1,
                offset: 0x20_0000,
                size: 0x500,
            },
            Section {
                sh_type: SHT_NOBITS,
                offset: 0x20_1300,
                size: 0x1d00,
            },
            Section {
                sh_type: 3,
                offset: 0x20_1300,
                size: 0x40,
            },
        ];
        elf(machine, e_type, 0x20_1500, &segments, &sections, 0x20_1340)
    }

    #[test]
    fn cuts_zero_padding_and_preserves_mapped_bytes() {
        let original = padded_executable(EM_X86_64, ET_EXEC);
        let compacted = compact_load_padding(original.clone());

        // Padding runs from the page after the first segment (0x2000) to the
        // 2 MiB-aligned segment (0x200000).
        let shift = 0x20_0000 - 0x2000;
        assert_eq!(compacted.len(), original.len() - shift);
        // Everything before the cut is unchanged apart from the header
        // offsets and the program header table entries patched below.
        let headers_end = 64 + 3 * PHDR_SIZE;
        assert_eq!(&compacted[..0x20], &original[..0x20]);
        assert_eq!(&compacted[0x30..64], &original[0x30..64]);
        assert_eq!(
            &compacted[headers_end..0x2000],
            &original[headers_end..0x2000]
        );
        // Everything after the cut moved verbatim up to the (patched) section
        // header table.
        assert_eq!(
            &compacted[0x2000..0x20_1340 - shift],
            &original[0x20_0000..0x20_1340]
        );

        // Program headers: first unchanged, later ones moved and realigned.
        assert_eq!(get_u64(&compacted, 64 + 8), 0);
        assert_eq!(get_u64(&compacted, 64 + PHDR_SIZE + 8), 0x2000);
        assert_eq!(get_u64(&compacted, 64 + PHDR_SIZE + 48), 0x2000);
        assert_eq!(get_u64(&compacted, 64 + PHDR_SIZE + 16), 0x60_0000);
        assert_eq!(get_u64(&compacted, 64 + 2 * PHDR_SIZE + 8), 0x3000);
        assert_eq!(get_u64(&compacted, 64 + 2 * PHDR_SIZE + 48), 0x1000);

        // Section header table and section offsets moved by the same amount.
        let shoff = get_u64(&compacted, 0x28);
        assert_eq!(shoff, 0x20_1340 - shift as u64);
        let section_offset =
            |index: usize| get_u64(&compacted, shoff as usize + index * SHDR_SIZE + 0x18);
        assert_eq!(section_offset(0), 0x1000);
        assert_eq!(section_offset(1), 0x2000);
        assert_eq!(section_offset(2), 0x3300);
        assert_eq!(section_offset(3), 0x3300);

        // Every segment's bytes are unchanged at its new offset.
        for (old, new, size) in [(0x20_0000, 0x2000, 0x500), (0x20_1000, 0x3000, 0x300)] {
            assert_eq!(&compacted[new..new + size], &original[old..old + size]);
        }

        // Idempotent.
        assert_eq!(compact_load_padding(compacted.clone()), compacted);
    }

    #[test]
    fn non_x86_64_cuts_whole_64k_pages_only() {
        // Architectures that may run 64 KiB-page kernels are cut in 64 KiB
        // steps, so the first segment's 64 KiB page stays intact.
        let original = padded_executable(183, ET_EXEC);
        let compacted = compact_load_padding(original.clone());
        assert_eq!(compacted.len(), original.len() - (0x20_0000 - 0x1_0000));
        assert_eq!(get_u64(&compacted, 64 + PHDR_SIZE + 8), 0x1_0000);
        assert_eq!(get_u64(&compacted, 64 + PHDR_SIZE + 48), 0x1_0000);
        // The data segment keeps its 64 KiB congruence.
        assert_eq!(get_u64(&compacted, 64 + 2 * PHDR_SIZE + 8), 0x1_1000);
    }

    #[test]
    fn leaves_unsupported_or_unsafe_images_untouched() {
        // Position-independent executables use p_align to place the image.
        let pie = padded_executable(EM_X86_64, 3);
        assert_eq!(compact_load_padding(pie.clone()), pie);

        // Non-zero bytes inside the padding.
        let mut dirty = padded_executable(EM_X86_64, ET_EXEC);
        dirty[0x10_0000] = 1;
        assert_eq!(compact_load_padding(dirty.clone()), dirty);

        // Segments that are not page-congruent cannot be mapped anyway.
        let mut misaligned = padded_executable(EM_X86_64, ET_EXEC);
        misaligned[64 + 2 * PHDR_SIZE + 16] = 0x80;
        assert_eq!(compact_load_padding(misaligned.clone()), misaligned);

        // Not ELF, truncated, big-endian.
        assert_eq!(compact_load_padding(b"MZ\0\0".to_vec()), b"MZ\0\0".to_vec());
        let truncated = padded_executable(EM_X86_64, ET_EXEC)[..40].to_vec();
        assert_eq!(compact_load_padding(truncated.clone()), truncated);
        let mut big_endian = padded_executable(EM_X86_64, ET_EXEC);
        big_endian[5] = 2;
        assert_eq!(compact_load_padding(big_endian.clone()), big_endian);
    }

    #[test]
    fn real_base_binary_still_runs_after_compaction() -> Result<(), Box<dyn std::error::Error>> {
        let Some(cache) = std::env::var_os("PKG_RUST_REAL_CACHE") else {
            eprintln!("skipping real base compaction check: PKG_RUST_REAL_CACHE is not set");
            return Ok(());
        };
        let mut found = None;
        for entry in std::fs::read_dir(std::path::Path::new(&cache).join("v3.6"))? {
            let path = entry?.path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if name.starts_with("fetched-v22") && name.ends_with("-linux-x64") {
                found = Some(path);
            }
        }
        let Some(base) = found else {
            eprintln!("skipping real base compaction check: no node22 linux-x64 base");
            return Ok(());
        };
        let original = std::fs::read(&base)?;
        let compacted = compact_load_padding(original.clone());
        assert!(compacted.len() < original.len());
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("node");
        std::fs::write(&exe, &compacted)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        }
        for flags in [&[][..], &["--use-largepages=on"][..]] {
            let output = std::process::Command::new(&exe)
                .env("PKG_EXECPATH", "PKG_INVOKE_NODEJS")
                .args(flags)
                .arg("-p")
                .arg("require('crypto').createHash('sha256').update('x').digest('hex').slice(0, 8) + ' ' + new Intl.NumberFormat('en-US').format(1234.5)")
                .output()?;
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                "2d711642 1,234.5"
            );
            assert!(output.stderr.is_empty(), "{output:?}");
        }
        Ok(())
    }
}
