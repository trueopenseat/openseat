//! The server roles of accounts and groups.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, input};

#[test]
#[ignore = "T4"]
fn an_administrator_and_an_account_manager_give_roles_from_the_hubs_list() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let admin = hub.admin_person();
    let seen = drive(
        "roles_people.cjs",
        &input(&hub, &[("admin", &admin.cookie)]),
        String::new,
    );
    complaints_are(&seen, vec![]);
}
