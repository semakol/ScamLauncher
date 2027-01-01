fn main() {
    // Build once on agent source changes, not on each launcher edit.
    let root = std::path::Path::new("../../game-proxy");
    println!("cargo:rerun-if-changed=../../game-proxy/src");
    println!("cargo:rerun-if-changed=../../game-proxy/pom.xml");
    let jar = root.join("target/scam-game-proxy.jar");
    let modified = |p: &std::path::Path| p.metadata().and_then(|m| m.modified()).ok();
    if !jar.exists()
        || [
            "pom.xml",
            "src/main/java/ru/semakol/gameproxy/GameProxy.java",
        ]
        .iter()
        .any(|p| modified(&root.join(p)) > modified(&jar))
    {
        let mvn = if cfg!(windows) { "mvn.cmd" } else { "mvn" };
        let status = std::process::Command::new(mvn)
            .args(["-B", "-ntp", "package"])
            .current_dir(root)
            .status()
            .expect("Install Maven 3.9+ and JDK 17+ to build the Minecraft proxy");
        assert!(status.success(), "Minecraft proxy build failed");
    }
    tauri_build::build()
}
