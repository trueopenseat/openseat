//! The role picker of an access rule.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, input};

#[test]
#[ignore = "T3"]
fn the_picker_disables_a_role_beyond_the_persons_own_and_says_why() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let admin = hub.admin_person();
    let seen = drive(
        "roles_access.cjs",
        &input(&hub, &[("admin", &admin.cookie)]),
        String::new,
    );
    complaints_are(&seen, vec![]);
}
