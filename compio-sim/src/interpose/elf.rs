//! Looks for a symbol name in the symbol table of an ELF file, for the
//! start-up self-test.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// `SHT_SYMTAB`: a section holding the full symbol table.
const SHT_SYMTAB: u32 = 2;

/// Whether the symbol table of the 64-bit little-endian ELF file at `path`
/// has a name containing `needle`.
///
/// Returns `None` when the file has no symbol table (it was stripped) or is
/// not such an ELF file.
pub(crate) fn symbols_contain(path: &Path, needle: &[u8]) -> io::Result<Option<bool>> {
    let mut file = File::open(path)?;
    let mut header = [0; 64];
    file.read_exact(&mut header)?;
    // Magic, 64-bit, little-endian.
    if header[..4] != *b"\x7fELF" || header[4] != 2 || header[5] != 1 {
        return Ok(None);
    }
    let sections_at = u64_at(&header, 0x28);
    let section_size = u64::from(u16_at(&header, 0x3a));
    let sections = u64::from(u16_at(&header, 0x3c));
    if section_size < 64 {
        return Ok(None);
    }

    let read_section = |file: &mut File, index: u64| -> io::Result<[u8; 64]> {
        let mut section = [0; 64];
        file.seek(SeekFrom::Start(sections_at + index * section_size))?;
        file.read_exact(&mut section)?;
        Ok(section)
    };
    for index in 0..sections {
        let section = read_section(&mut file, index)?;
        if u32_at(&section, 0x04) != SHT_SYMTAB {
            continue;
        }
        // The symbol table names its string table in `sh_link`.
        let strings = read_section(&mut file, u64::from(u32_at(&section, 0x28)))?;
        let offset = u64_at(&strings, 0x18);
        let size = usize::try_from(u64_at(&strings, 0x20))
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        let mut names = vec![0; size];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut names)?;
        return Ok(Some(names.windows(needle.len()).any(|w| w == needle)));
    }
    Ok(None)
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(word)
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_symbols_of_this_binary() {
        let exe = Path::new("/proc/self/exe");
        assert_eq!(symbols_contain(exe, b"clock_gettime").unwrap(), Some(true));
        // Spelled at run time, so that the string is in no section at all.
        let missing = ["no_such", "_symbol_", "anywhere"].concat();
        assert_eq!(
            symbols_contain(exe, missing.as_bytes()).unwrap(),
            Some(false)
        );
    }

    #[test]
    fn a_file_that_is_not_elf_has_no_symbols() {
        let exe = Path::new("/proc/self/cmdline");
        assert!(matches!(symbols_contain(exe, b"x"), Ok(None) | Err(_)));
    }
}
