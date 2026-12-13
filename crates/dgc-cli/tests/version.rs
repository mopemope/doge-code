mod common;

#[test]
fn dgc_reports_its_name_and_version() {
    let output = common::unsupervised_command(env!("CARGO_BIN_EXE_dgc"))
        .arg("--version")
        .output()
        .expect("dgc should start");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).expect("version output is UTF-8");
    assert_eq!(stdout.trim(), concat!("dgc ", env!("CARGO_PKG_VERSION")));
}
