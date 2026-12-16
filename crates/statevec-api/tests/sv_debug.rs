//! What `sv_debug!` accepts: a line that formats values already read
//! compiles; a read through the transaction or a mutation in an argument
//! does not, since either would run only while the node captures.
#[test]
fn arguments_are_values_already_read() {
    let cases = trybuild::TestCases::new();
    cases.pass("tests/sv_debug/pass/*.rs");
    cases.compile_fail("tests/sv_debug/fail/*.rs");
}
