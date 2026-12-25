#![forbid(unsafe_code)]

// What fails only once a generic type is used shows when a case is built, not when it is only
// checked. trybuild builds when a case beside it passes.
#[test]
fn a_mistake_in_a_generic_type_stops_the_build() {
    let cases = trybuild::TestCases::new();
    cases.pass("tests/ui_build/read_from_a_generic_type.rs");
    cases.compile_fail("tests/ui_build/read_from_a_generic_dto.rs");
}
