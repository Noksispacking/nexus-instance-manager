//! Puts the Nexus icon and the version details that Windows shows (in Explorer, Task
//! Manager and UAC prompts) in the .exe.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/nexus.ico");
    if std::env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }
    winresource::WindowsResource::new()
        // Id 1: Explorer shows the first icon, and `browser` loads it by this id.
        .set_icon_with_id("assets/nexus.ico", "1")
        .set("ProductName", "Nexus Instance Manager")
        .set("FileDescription", "Nexus Instance Manager")
        .compile()
        .expect("cannot compile the program's resources");
}
