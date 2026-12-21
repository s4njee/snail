fn main() {
    println!("cargo:rerun-if-changed=assets/windows/snail.rc");
    println!("cargo:rerun-if-changed=assets/windows/snail.ico");
    println!("cargo:rerun-if-env-changed=SNAIL_UPDATE_PUBLIC_KEY");
    println!("cargo:rerun-if-env-changed=SNAIL_UPDATE_FEED");

    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        // rustc embeds the process manifest on MSVC. Only add the icon and version resource.
        let icon = std::fs::canonicalize("assets/windows/snail.ico").expect("locate Windows icon");
        // Strip canonicalize's verbatim Windows path prefix before giving it to the RC tool.
        let icon = icon
            .to_str()
            .expect("Unicode Windows icon path")
            .trim_start_matches(r"\\?\")
            .replace('\\', "/");
        let version = std::env::var("CARGO_PKG_VERSION").expect("Cargo package version");
        let version_numbers = ["MAJOR", "MINOR", "PATCH"].map(|part| {
            std::env::var(format!("CARGO_PKG_VERSION_{part}"))
                .expect("Cargo version component")
                .parse::<u16>()
                .expect("Windows version components fit in 16 bits")
        });
        let [major, minor, patch] = version_numbers;
        let resource = include_str!("assets/windows/snail.rc")
            .replace("@ICON_PATH@", &icon)
            .replace("@VERSION_NUMBERS@", &format!("{major},{minor},{patch},0"))
            .replace("@VERSION_TEXT@", &version);
        let path =
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo output directory"))
                .join("snail.rc");
        std::fs::write(&path, resource).expect("write Windows version resource");
        embed_resource::compile_for(path, &["snail", "snail-cli"], embed_resource::NONE)
            .manifest_optional()
            .expect("compile Snail’s Windows icon and version metadata");
    }
}
