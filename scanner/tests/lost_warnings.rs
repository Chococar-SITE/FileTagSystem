//! The warnings of a scan are for whoever reads them. It does not need that
//! somebody does.

use std::process::{Command, Stdio};

#[test]
fn a_scan_goes_on_when_nobody_reads_its_warnings() {
    let dir = tempfile::tempdir().unwrap();
    for f in ["a.txt", "much-too-long.txt", "z.txt"] {
        std::fs::write(dir.path().join(f), b"x").unwrap();
    }
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_filetag-scanner"))
        .args(["scan", "--max-path-length", "5", "--root"])
        .arg(dir.path())
        .stderr(Stdio::from(writer))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let found = String::from_utf8(out.stdout).unwrap();
    assert!(
        found.contains("a.txt") && found.contains("z.txt"),
        "{found}"
    );
    assert!(!found.contains("much"), "{found}");
}
