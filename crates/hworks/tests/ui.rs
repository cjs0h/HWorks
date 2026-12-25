#![forbid(unsafe_code)]

// The .stderr files hold the compiler's own words, which change from one release to the next.
#[rustversion::attr(
    not(stable(1.100)),
    ignore = "tests/ui records what stable Rust 1.100 says: to record another release, run \
              `TRYBUILD=overwrite cargo test -p hworks --features sqlite,postgres,mysql \
              --test ui -- --ignored` and name that release in tests/ui.rs"
)]
#[test]
fn mistakes_stop_the_build_with_a_clear_error() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/ui/*.rs");
}
