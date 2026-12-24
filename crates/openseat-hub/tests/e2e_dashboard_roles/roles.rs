//! The Roles screens.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, input};

#[test]
#[ignore = "T5"]
fn an_administrator_makes_changes_and_deletes_a_role_by_reviews() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let admin = hub.admin_person();
    let seen = drive(
        "roles_roles.cjs",
        &input(&hub, &[("admin", &admin.cookie)]),
        String::new,
    );
    complaints_are(&seen, vec![]);
}
