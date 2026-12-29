# The dashboard's accessibility checks

The dashboard aims at WCAG 2.2 level AA. It is a goal, not a strict
requirement. There are two kinds of check: one a machine makes every week,
and one a person may make with a screen reader.

## What a machine tests

The program `crates/openseat-hub/tests/e2e_dashboard_axe.rs` runs axe-core over
the screens of the dashboard in Chromium, with the tags `wcag2a`, `wcag2aa`,
`wcag21a`, `wcag21aa` and `wcag22aa`. It does so in both colour schemes and at
320 and at 1280 pixels, after nothing on the page is busy. The screens are:

*   the list of spaces, with spaces and with none;
*   every part a space shows, for a service and for a job;
*   one run, one deployment, and the log of one instance;
*   the ten parts of Administration, and the forms of Integrations;
*   the Roles screens: the page of a role, open for editing, the page of a
    locked role, the form of a new server role, and the form of a new space role
    with the Hub's refusal under its button;
*   the choice of a role, for an access rule and for an account;
*   the page and the access of a space that a galaxy owns;
*   the person's tokens, with what one of them can do now;
*   the list of galaxies, with an offer in it and with nothing; the four parts
    of a galaxy, with their forms open, the panel that offers a space, the
    panels that connect and change a volume, and the Hub's refusal of a new
    member under its button;
*   the page for an address that is no screen, and the refusal of a space and
    of a galaxy that is not there, with its code and link.

The test fails on any finding, and on any page that scrolls sideways. A finding
may be accepted only as a row of the constant `EXCEPTIONS` in that file, with
the rule, the address and the reason in words. The constant is empty.

The test runs only with `OPENSEAT_TEST_AXE=1`, so that the full run does not
grow. The weekly job `axe` of `.github/workflows/browsers.yml` sets it, and it
can be started by hand. It needs the one development tool of the browser tests:

```bash
cd crates/openseat-hub/tests/browser
npm ci --ignore-scripts
```

axe-core is a tool of the tests. Nothing of it is served by the Hub or shipped.
A machine cannot tell whether a page makes sense to a person. That is the next
part.

## What a person may check

These checks are optional. No change and no release waits for them. This part
is for whoever chooses to make them.

The quick check is made with NVDA and Firefox, and with VoiceOver and Safari,
over the journeys of the screens a piece changed. Each journey is done with
the keyboard and the screen reader alone, and ends when the person knows what
happened without looking at the page.

1.  **Sign in and read the list.** Open the dashboard. The screen reader says
    the page's name, the heading "Spaces", and the table. A person can reach
    the first space with the headings or the links.
2.  **An empty list.** Sign in as a person with no space. The reader says why
    the list is empty, and, for a publisher, the command that makes one. A
    viewer is told whom to ask and is offered no command.
3.  **A refusal.** Open a space that is not there. The reader announces the
    refusal once, with its code, and the link to its entry in the
    troubleshooting page can be reached and opened.
4.  **A review and back.** Change a setting of a space. The reader says that a
    review was made, the person agrees on the Hub's page, comes back, and
    hears the outcome ("The change was made.") with the keyboard on the new
    screen.
5.  **The log of one instance, with the filter.** Open a log. The note names the
    instance. Turn off "Standard error": its lines go and the Hub's own lines stay.

Report anything that stops a journey as a problem of the dashboard. A check
nobody has made is recorded as open. An open check holds up nothing.

## What was checked

| Date | Release | Pair | Journey | Result |
| --- | --- | --- | --- | --- |
| - | - | NVDA and Firefox | Sign in and read the list | open |
| - | - | NVDA and Firefox | An empty list | open |
| - | - | NVDA and Firefox | A refusal | open |
| - | - | NVDA and Firefox | A review and back | open |
| - | - | NVDA and Firefox | The log of one instance, with the filter | open |
| - | - | VoiceOver and Safari | Sign in and read the list | open |
| - | - | VoiceOver and Safari | An empty list | open |
| - | - | VoiceOver and Safari | A refusal | open |
| - | - | VoiceOver and Safari | A review and back | open |
| - | - | VoiceOver and Safari | The log of one instance, with the filter | open |
