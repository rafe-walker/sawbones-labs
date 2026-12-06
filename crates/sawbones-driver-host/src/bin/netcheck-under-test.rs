//! The netcheck driver, built into a binary of this package for the tests
//! (`tests/netcheck.rs`). The code is the production driver's
//! (`saw_driver_netcheck::cli_main`), not a copy: cargo gives a test the
//! binaries of its own package only.

fn main() -> std::process::ExitCode {
    saw_driver_netcheck::cli_main()
}
