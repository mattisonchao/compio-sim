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
