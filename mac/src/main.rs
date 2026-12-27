fn main() {
    #[cfg(target_os = "macos")]
    tether_mac::run();
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("This is the Mac app. On this system, use the terminal client: tether");
        std::process::exit(1);
    }
}
