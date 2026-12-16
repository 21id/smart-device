use slint_build::{CompilerConfiguration, EmbedResourcesKind};

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("espidf") {
        embuild::espidf::sysenv::output();
    }
    // Optional private LAN CA (PEM). Embedded as a trust anchor; never a certificate-check bypass.
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("smart-ca.pem");
    let mut pem = Vec::new();
    if let Ok(path) = std::env::var("SMART_CA_PEM") {
        if !path.trim().is_empty() {
            println!("cargo:rerun-if-changed={path}");
            pem = std::fs::read(&path).unwrap_or_else(|e| panic!("SMART_CA_PEM {path}: {e}"));
            let text = std::str::from_utf8(&pem).expect("SMART_CA_PEM must be PEM text");
            assert!(
                text.contains("-----BEGIN CERTIFICATE-----") && !text.contains("PRIVATE KEY"),
                "SMART_CA_PEM must be a PEM certificate (no private key)"
            );
            pem.push(0); // mbedTLS expects a NUL-terminated PEM
        }
    }
    std::fs::write(out, pem).unwrap();
    for v in [
        "SMART_CA_PEM",
        "SMART_WIFI_SSID",
        "SMART_WIFI_PASS",
        "SMART_API_URL",
        "SMART_DEVICE_TOKEN",
    ] {
        println!("cargo:rerun-if-env-changed={v}");
    }
    let cfg =
        CompilerConfiguration::new().embed_resources(EmbedResourcesKind::EmbedForSoftwareRenderer);
    slint_build::compile_with_config("ui/main.slint", cfg).expect("slint compile failed");
}
