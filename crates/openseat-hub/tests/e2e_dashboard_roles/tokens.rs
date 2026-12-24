//! The list of the person's own tokens.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, input};

#[test]
#[ignore = "T6"]
fn a_person_reads_their_own_tokens_and_what_each_gives_now() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let admin = hub.admin_person();
    let seen = drive(
        "roles_tokens.cjs",
        &input(&hub, &[("admin", &admin.cookie)]),
        String::new,
    );
    complaints_are(&seen, vec![]);
}
