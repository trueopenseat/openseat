//! The text of a mail (C9). Every text in it is the Hub's own except the
//! title, which is the publisher's: it is cleaned and goes in the body
//! only, never in a header.

use openseat_types::mail::{
    Address, FollowMailFacts, MailFacts, MailMessage, MailReason, MailResult, clean_title,
};

/// The mail about one run, to one recipient.
pub fn compose(facts: &MailFacts) -> MailMessage {
    let space = &facts.space;
    // A variant's name follows the rules of a space's name: lower-case
    // letters, digits and `-`. Its values are never in a mail (C16).
    let subject = match &facts.variant {
        Some(variant) => format!(
            "[{}] {}, variant {}: run {}",
            facts.hub_host,
            space,
            variant,
            facts.result.as_str()
        ),
        None => format!(
            "[{}] {}: run {}",
            facts.hub_host,
            space,
            facts.result.as_str()
        ),
    };
    let mut body = String::new();
    body.push_str(&format!("Space:    {space}\n"));
    if let Some(variant) = &facts.variant {
        body.push_str(&format!("Variant:  {}\n", one_line(variant)));
    }
    if let Some(title) = facts.title.as_deref().map(clean_title)
        && !title.is_empty()
    {
        body.push_str(&format!("Title:    {title}\n"));
    }
    body.push_str(&format!("Version:  {}\n", facts.version));
    body.push_str(&format!("Run:      {}\n", run_line(facts)));
    let result = match (&facts.result, &facts.reason) {
        (MailResult::Succeeded, _) | (_, None) => facts.result.as_str().to_owned(),
        (result, Some(reason)) => format!("{} ({reason})", result.as_str()),
    };
    body.push_str(&format!("Result:   {result}\n\n"));
    if facts.result == MailResult::Succeeded {
        body.push_str(&format!("Open: {}\n\n", facts.url));
    } else {
        body.push_str(&format!("Log: openseat runs log {}\n\n", facts.run));
    }
    let why = match &facts.why {
        MailReason::Role(role) => match role {
            openseat_types::mail::MailRole::Owner => format!("you are the owner of {space}"),
            openseat_types::mail::MailRole::Collaborators => {
                format!("you are a collaborator on {space}")
            }
            openseat_types::mail::MailRole::Viewers => format!("you are a viewer of {space}"),
        },
        MailReason::Listed => format!("the owner of {space} listed this address"),
    };
    body.push_str(&format!(
        "You get this mail because {why}. To stop all mail from this Hub:\n\
         openseat account mail off\n"
    ));
    MailMessage {
        to: facts.to.clone(),
        subject: one_line(&subject),
        body,
    }
}

/// The mail to a source owner about a commit that following will not try
/// again (stage 3a, C15).
pub fn compose_follow_failed(facts: &FollowMailFacts) -> MailMessage {
    let space = &facts.space;
    let short: String = facts.commit.chars().take(12).collect();
    let subject = format!(
        "[{}] {space}: commit {short} was not deployed",
        facts.hub_host
    );
    let mut body = String::new();
    body.push_str(&format!("Space:    {space}\n"));
    if let Some(title) = facts.title.as_deref().map(clean_title)
        && !title.is_empty()
    {
        body.push_str(&format!("Title:    {title}\n"));
    }
    body.push_str(&format!(
        "Source:   {} at {}\n",
        facts.repository, facts.git_ref
    ));
    body.push_str(&format!("Commit:   {}\n", facts.commit));
    body.push_str(&format!("Result:   failed ({})\n\n", facts.reason));
    body.push_str(
        "Following will not try this commit again. The space keeps its \
         active version.\n",
    );
    if let Some(deployment) = facts.deployment {
        body.push_str(&format!("Log: openseat deploy --follow {deployment}\n"));
    }
    body.push_str(&format!(
        "To try it again: openseat deploy {space} --from-source\n\n"
    ));
    body.push_str(&format!(
        "You get this mail because {space} follows its source with your \
         account. To stop all mail from this Hub:\n\
         openseat account mail off\n"
    ));
    MailMessage {
        to: facts.to.clone(),
        subject: one_line(&subject),
        body,
    }
}

/// The mail of `openseat admin mail test`.
pub fn compose_test(hub_host: &str, to: Address) -> MailMessage {
    MailMessage {
        to,
        subject: one_line(&format!("[{hub_host}] test mail")),
        body: format!(
            "This is a test mail from the Hub at {hub_host}, sent by an \
             administrator.\nIf it reached you, the Hub can send mail.\n"
        ),
    }
}

/// `<run id>, started <time>, took <duration>`.
fn run_line(facts: &MailFacts) -> String {
    match facts.started_at {
        None => format!("{}, never started", facts.run),
        Some(started) => {
            let took = facts
                .finished_at
                .map(|end| duration((end - started).max(0)))
                .unwrap_or_else(|| "an unknown time".to_owned());
            format!("{}, started {}, took {took}", facts.run, utc(started))
        }
    }
}

/// A header holds one line: anything that could end it is removed. The
/// texts here are the Hub's own; this is a second guard.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Milliseconds as `3 s`, `2 min 5 s` or `1 h 4 min`.
fn duration(millis: i64) -> String {
    let seconds = millis / 1000;
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h} h {m} min")
    } else if m > 0 {
        format!("{m} min {s} s")
    } else {
        format!("{s} s")
    }
}

/// Milliseconds since the epoch as `2026-12-04 07:00:03 UTC`.
fn utc(millis: i64) -> String {
    let seconds = millis.div_euclid(1000);
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let (y, mo, d) = civil(days);
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// Days since 1970-01-01 as a date of the proleptic Gregorian calendar.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::id::RunId;
    use openseat_types::mail::MailRole;

    fn facts(result: MailResult) -> MailFacts {
        MailFacts {
            hub_host: "hub.example.com".into(),
            space: "sales-report".into(),
            variant: None,
            title: Some("Weekly sales".into()),
            version: 4,
            run: RunId::new(),
            started_at: Some(1_796_367_603_000),
            finished_at: Some(1_796_367_603_000 + 125_000),
            result,
            reason: (result != MailResult::Succeeded).then(|| "run.failed".into()),
            url: "https://sales-report.apps.example.com/".into(),
            to: Address::parse("bob@example.com").unwrap(),
            why: MailReason::Role(MailRole::Viewers),
        }
    }

    #[test]
    fn a_mail_about_a_run_that_succeeded() {
        let f = facts(MailResult::Succeeded);
        let mail = compose(&f);
        assert_eq!(
            mail.subject,
            "[hub.example.com] sales-report: run succeeded"
        );
        assert_eq!(mail.to.as_str(), "bob@example.com");
        let expected = format!(
            "Space:    sales-report\n\
             Title:    Weekly sales\n\
             Version:  4\n\
             Run:      {}, started 2026-12-04 07:00:03 UTC, took 2 min 5 s\n\
             Result:   succeeded\n\
             \n\
             Open: https://sales-report.apps.example.com/\n\
             \n\
             You get this mail because you are a viewer of sales-report. To stop all mail from this Hub:\n\
             openseat account mail off\n",
            f.run
        );
        assert_eq!(mail.body, expected);
    }

    #[test]
    fn a_failure_names_its_code_and_the_log_not_the_address() {
        for (result, word) in [
            (MailResult::Failed, "failed"),
            (MailResult::TimedOut, "timed out"),
            (MailResult::Lost, "lost"),
        ] {
            let mut f = facts(result);
            f.why = MailReason::Listed;
            let mail = compose(&f);
            assert_eq!(
                mail.subject,
                format!("[hub.example.com] sales-report: run {word}")
            );
            assert!(
                mail.body
                    .contains(&format!("Result:   {word} (run.failed)\n"))
            );
            assert!(
                mail.body
                    .contains(&format!("Log: openseat runs log {}\n", f.run))
            );
            assert!(!mail.body.contains("Open:"));
            assert!(
                mail.body
                    .contains("because the owner of sales-report listed this address.")
            );
        }
    }

    #[test]
    fn the_title_stays_in_the_body_on_one_line() {
        let mut f = facts(MailResult::Succeeded);
        f.title = Some("Report\r\nBcc: x@evil.example\n\u{202e}".into());
        let mail = compose(&f);
        assert!(!mail.subject.contains("Report"));
        assert!(mail.body.contains("Title:    Report Bcc: x@evil.example\n"));
        assert!(!mail.body.contains('\r'));
        assert!(!mail.body.contains('\u{202e}'));
        // A title of nothing but control characters leaves no line.
        f.title = Some("\n\t".into());
        assert!(!compose(&f).body.contains("Title:"));
        f.title = None;
        assert!(!compose(&f).body.contains("Title:"));
    }

    #[test]
    fn a_mail_about_a_variants_run_names_it_and_links_to_it() {
        let mut f = facts(MailResult::Succeeded);
        f.variant = Some("apac".into());
        f.url = "https://sales-report.apps.example.test/.openseat/variants/apac/".into();
        f.to = Address::parse("apac-sales@example.test").unwrap();
        f.why = MailReason::Listed;
        let mail = compose(&f);
        assert_eq!(
            mail.subject,
            "[hub.example.com] sales-report, variant apac: run succeeded"
        );
        let expected = format!(
            "Space:    sales-report\n\
             Variant:  apac\n\
             Title:    Weekly sales\n\
             Version:  4\n\
             Run:      {}, started 2026-12-04 07:00:03 UTC, took 2 min 5 s\n\
             Result:   succeeded\n\
             \n\
             Open: https://sales-report.apps.example.test/.openseat/variants/apac/\n\
             \n\
             You get this mail because the owner of sales-report listed this address. To stop all mail from this Hub:\n\
             openseat account mail off\n",
            f.run
        );
        assert_eq!(mail.body, expected);
        f.result = MailResult::Failed;
        f.reason = Some("run.failed".into());
        let mail = compose(&f);
        assert_eq!(
            mail.subject,
            "[hub.example.com] sales-report, variant apac: run failed"
        );
        assert!(mail.body.contains("Variant:  apac\n"));
        assert!(
            mail.body
                .contains(&format!("Log: openseat runs log {}\n", f.run))
        );
    }

    #[test]
    fn runs_that_never_started_and_long_runs() {
        let mut f = facts(MailResult::Lost);
        f.started_at = None;
        assert!(
            compose(&f)
                .body
                .contains(&format!("Run:      {}, never started\n", f.run))
        );
        assert_eq!(duration(3_725_000), "1 h 2 min");
        assert_eq!(duration(999), "0 s");
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(951_825_600_000), "2000-02-29 12:00:00 UTC");
    }

    #[test]
    fn a_mail_about_a_commit_following_gave_up() {
        let deployment = openseat_types::id::DeploymentId::new();
        let mut f = FollowMailFacts {
            hub_host: "hub.example.com".into(),
            space: "sales-report".into(),
            title: Some("Weekly\nsales".into()),
            repository: "acme/reports".into(),
            git_ref: "main".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            reason: "build.failed".into(),
            deployment: Some(deployment),
            to: Address::parse("carl@example.com").unwrap(),
        };
        let mail = compose_follow_failed(&f);
        assert_eq!(
            mail.subject,
            "[hub.example.com] sales-report: commit 0123456789ab was not deployed"
        );
        let expected = format!(
            "Space:    sales-report\n\
             Title:    Weekly sales\n\
             Source:   acme/reports at main\n\
             Commit:   0123456789abcdef0123456789abcdef01234567\n\
             Result:   failed (build.failed)\n\
             \n\
             Following will not try this commit again. The space keeps its active version.\n\
             Log: openseat deploy --follow {deployment}\n\
             To try it again: openseat deploy sales-report --from-source\n\
             \n\
             You get this mail because sales-report follows its source with your account. To stop all mail from this Hub:\n\
             openseat account mail off\n"
        );
        assert_eq!(mail.body, expected);
        f.deployment = None;
        assert!(!compose_follow_failed(&f).body.contains("Log:"));
    }

    #[test]
    fn the_test_mail() {
        let mail = compose_test("hub.example.com", Address::parse("a@example.com").unwrap());
        assert_eq!(mail.subject, "[hub.example.com] test mail");
        assert!(mail.body.contains("hub.example.com"));
    }
}
