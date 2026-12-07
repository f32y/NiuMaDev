use super::read_process_memory;

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[test]
fn reports_nonzero_resident_memory_on_supported_platforms() {
    let snapshot = read_process_memory().expect("resident memory sample available");

    assert!(snapshot.resident_bytes > 0);
}
