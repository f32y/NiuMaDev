use super::read_process_memory;

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn reports_nonzero_resident_memory_on_unix() {
    let snapshot = read_process_memory().expect("resident memory sample available");

    assert!(snapshot.resident_bytes > 0);
}
