//! Header and cookie removal and addition.

mod common;

use common::TestSigner;
use http::{HeaderMap, HeaderName, HeaderValue};
use openseat_proxy::forward::Forwarded;
use openseat_proxy::rewrite::{
    AltAuth, AuthorizationRule, Outgoing, Prefixes, alt_auth, bearer, confine_set_cookie,
    confine_to_prefix, identity_token, is_hub_cookie, prefix_targets, request_headers,
    response_headers, rewrite_set_cookie, strip_hub_cookies,
};
use openseat_types::id::{ContentSessionId, SpaceId, TokenId, UserId};
use openseat_types::ports::{Credential, SessionScope, SignPurpose, Signer, Viewer};

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_bytes(value.as_bytes()).unwrap(),
        );
    }
    map
}

fn forwarded() -> Forwarded {
    Forwarded {
        client: "203.0.113.9".parse().unwrap(),
        https: true,
        host: "sales.apps.example.com".to_owned(),
        chain: "203.0.113.9".to_owned(),
    }
}

fn viewer(name: &str, groups: &[&str]) -> Viewer {
    Viewer {
        user_id: UserId::new(),
        name: name.to_owned(),
        groups: groups.iter().map(|g| (*g).to_owned()).collect(),
        credential: Credential::ContentSession {
            id: ContentSessionId::new(),
            scope: SessionScope::Host,
        },
        ends_at: None,
    }
}

fn rewritten(
    sent: &[(&str, &str)],
    viewer: Option<&Viewer>,
    identity: bool,
    ws: bool,
) -> HeaderMap {
    rewritten_under(sent, viewer, identity, ws, AuthorizationRule::Hub)
}

fn rewritten_under(
    sent: &[(&str, &str)],
    viewer: Option<&Viewer>,
    identity: bool,
    ws: bool,
    authorization: AuthorizationRule,
) -> HeaderMap {
    let mut map = headers(sent);
    let forwarded = forwarded();
    request_headers(
        &mut map,
        &Outgoing {
            viewer,
            identity_headers: identity,
            identity_token: identity,
            space_id: SpaceId::new(),
            signer: &TestSigner,
            forwarded: &forwarded,
            prefix: "",
            request_id: "req-1",
            websocket: ws,
            now_s: 1_800_000_000,
            authorization,
            connect_identity: false,
        },
    );
    map
}

fn get<'a>(map: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = map.get_all(name).iter();
    let value = values.next()?;
    assert!(values.next().is_none(), "{name} appears more than once");
    Some(value.to_str().unwrap())
}

#[test]
fn the_hub_s_cookie_names_are_recognised_with_and_without_a_prefix() {
    for name in [
        "__Host-openseat_session",
        "__Host-openseat_content",
        "__Host-openseat_route",
        "__Host-openseat_state",
        "openseat_session",
        "openseat_content",
        "openseat_route",
        "openseat_state",
        "__Secure-openseat_content",
        "__host-OPENSEAT_content",
        " openseat_route ",
        // In `host` mode the routing cookie is named after its space.
        "__Secure-openseat_route_018f0000-0000-7000-8000-000000000050",
        "openseat_route_018f0000-0000-7000-8000-000000000050",
        "__Secure-openseat_route_anything",
    ] {
        assert!(is_hub_cookie(name), "{name}");
    }
    for name in [
        "session",
        "openseat",
        "openseat_theme",
        "my_openseat_content",
        "openseat_router",
        "openseat_content_018f0000",
        "__Host-app",
        "",
    ] {
        assert!(!is_hub_cookie(name), "{name}");
    }
}

#[test]
fn hub_cookies_are_removed_and_the_application_s_are_kept_in_order() {
    let strip = |values: &[&str]| {
        strip_hub_cookies(values.iter().map(|v| v.as_bytes()))
            .map(|v| String::from_utf8(v).unwrap())
    };
    assert_eq!(
        strip(&["a=1; __Host-openseat_content=s; b=2;__Host-openseat_route=r;c=3"]).as_deref(),
        Some("a=1; b=2; c=3")
    );
    // Split over several headers, with odd spacing and a value with `=`.
    assert_eq!(
        strip(&[
            "a=x=y ;  openseat_state=1",
            "__Host-openseat_session=h",
            "b=2"
        ])
        .as_deref(),
        Some("a=x=y; b=2")
    );
    // A cookie without a value, named like a Hub cookie, goes too.
    assert_eq!(
        strip(&["__Host-openseat_content; a=1"]).as_deref(),
        Some("a=1")
    );
    assert_eq!(strip(&["__Host-openseat_content=s"]), None);
    assert_eq!(strip(&["; ;"]), None);
    assert_eq!(strip(&[]), None);
}

#[test]
fn a_request_loses_every_credential_and_every_claim_of_identity() {
    let out = rewritten(
        &[
            ("cookie", "__Host-openseat_content=s; theme=dark"),
            ("cookie", "__Host-openseat_route=r"),
            ("authorization", "Bearer ost_abcdef"),
            ("x-openseat-user", "mallory"),
            ("x-openseat-groups", "admins"),
            ("x-openseat-identity", "forged"),
            ("x-openseat-probe", "1"),
            ("X-OPENSEAT-Whatever", "x"),
            ("rstudio-connect-credentials", "{}"),
            ("posit-connect-credentials", "{}"),
            ("posit-connect-user-session-token", "t"),
            ("shiny-server-credentials", "{}"),
            ("x-forwarded-for", "6.6.6.6"),
            ("x-forwarded-proto", "http"),
            ("x-forwarded-host", "evil.net"),
            ("x-forwarded-prefix", "/evil"),
            ("x-forwarded-port", "1"),
            ("x-real-ip", "6.6.6.6"),
            ("forwarded", "for=6.6.6.6"),
            ("accept", "text/html"),
            (
                "traceparent",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            ),
        ],
        None,
        true,
        false,
    );
    assert_eq!(get(&out, "cookie"), Some("theme=dark"));
    for gone in [
        "authorization",
        "x-openseat-user",
        "x-openseat-groups",
        "x-openseat-identity",
        "x-openseat-probe",
        "x-openseat-whatever",
        "rstudio-connect-credentials",
        "posit-connect-credentials",
        "posit-connect-user-session-token",
        "shiny-server-credentials",
        "x-forwarded-prefix",
        "x-forwarded-port",
        "x-real-ip",
        "forwarded",
    ] {
        assert!(!out.contains_key(gone), "{gone} was passed on");
    }
    assert_eq!(get(&out, "x-forwarded-for"), Some("203.0.113.9"));
    assert_eq!(get(&out, "x-forwarded-proto"), Some("https"));
    assert_eq!(
        get(&out, "x-forwarded-host"),
        Some("sales.apps.example.com")
    );
    assert_eq!(get(&out, "x-openseat-request-id"), Some("req-1"));
    assert_eq!(get(&out, "accept"), Some("text/html"));
    assert!(
        get(&out, "traceparent").is_some(),
        "traceparent is passed on"
    );
}

#[test]
fn only_a_hub_token_is_taken_from_the_authorization_header() {
    for hub in [
        "Bearer ost_x",
        "bearer ost_x",
        "BEARER   ost_x",
        "Bearer osc_change",
        // Under any scheme, or none (C31).
        "Key ost_x",
        "Token ost_x",
        "Basic ost_x",
        "osc_change",
        "  ost_x  ",
        // A token of Posit Connect's form, the way its clients send it.
        "Key aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09",
        "key  aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09 ",
        // ... and under any other scheme, or none.
        "Bearer aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09",
        "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09",
        "Basic aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09",
        // A tab is a separator too.
        "Key\taZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09",
        "Key\tost_x",
        "Bearer\t\tosc_change",
        // So is a comma, between credentials in one value.
        "Basic dXNlcjpwYXNz,Bearer ost_x",
        "Basic dXNlcjpwYXNz, Key aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09",
        // Inside the marks of a parameter too.
        "Token token=\"ost_abc\"",
        "Digest username=\"ost_\"",
    ] {
        let out = rewritten(&[("authorization", hub)], None, true, false);
        assert!(!out.contains_key("authorization"), "{hub}");
    }
    for own in [
        "Basic dXNlcjpwYXNz",
        "Bearer eyJhbGciOi.app.token",
        "Digest username=\"lost_\"",
        // `Key` with any other shape is the application's.
        "Key abc",
        "Key aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ0",
        "Key aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09-",
        "Bearer\teyJhbGciOi.app.token",
        "Basic dXNlcjpwYXNz, Bearer app",
        // 31 or 33 letters and digits is not a Connect key's shape.
        "Bearer aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ0",
        "Basic aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09a",
    ] {
        let out = rewritten(&[("authorization", own)], None, true, false);
        assert_eq!(get(&out, "authorization"), Some(own));
    }
    // One Hub token among several values removes them all.
    let out = rewritten(
        &[
            ("authorization", "Basic abc"),
            ("authorization", "Bearer ost_x"),
        ],
        None,
        true,
        false,
    );
    assert!(!out.contains_key("authorization"));
    // So does a Connect-shaped one, under any scheme.
    let out = rewritten(
        &[
            ("authorization", "Bearer eyJhbGciOi.app.token"),
            ("authorization", "Bearer aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09"),
        ],
        None,
        true,
        false,
    );
    assert!(!out.contains_key("authorization"));
    // Several values of the application's own pass on, all of them.
    let out = rewritten(
        &[
            ("authorization", "Basic abc"),
            ("authorization", "Bearer app"),
        ],
        None,
        true,
        false,
    );
    assert_eq!(out.get_all("authorization").iter().count(), 2);
    assert_eq!(bearer(b"Bearer  abc "), Some("abc"));
    assert_eq!(bearer(b"Bearer"), None);
    assert_eq!(bearer(b"Basic abc"), None);
    assert_eq!(bearer(b"Bearer \xff"), None);
}

#[test]
fn hop_by_hop_headers_and_those_the_connection_header_names_are_removed() {
    let out = rewritten(
        &[
            ("connection", "keep-alive, X-Secret-Hop"),
            ("connection", "x-other-hop"),
            ("keep-alive", "timeout=5"),
            ("proxy-authorization", "Basic abc"),
            ("proxy-authenticate", "Basic"),
            ("proxy-connection", "keep-alive"),
            ("te", "trailers"),
            ("trailer", "X-Sum"),
            ("transfer-encoding", "chunked"),
            ("upgrade", "h2c"),
            ("x-secret-hop", "1"),
            ("x-other-hop", "2"),
            ("x-kept", "3"),
            ("content-length", "5"),
        ],
        None,
        true,
        false,
    );
    for gone in [
        "connection",
        "keep-alive",
        "proxy-authorization",
        "proxy-authenticate",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "x-secret-hop",
        "x-other-hop",
    ] {
        assert!(!out.contains_key(gone), "{gone} was passed on");
    }
    assert_eq!(get(&out, "x-kept"), Some("3"));
    assert_eq!(get(&out, "content-length"), Some("5"));
}

#[test]
fn a_connection_header_cannot_remove_what_the_hub_adds() {
    // Naming the identity headers as hop-by-hop removes the client's
    // copies, not the Hub's, which are added afterwards.
    let alice = viewer("alice", &["staff"]);
    let out = rewritten(
        &[
            (
                "connection",
                "x-openseat-user, x-openseat-identity, x-forwarded-for, cookie",
            ),
            ("x-openseat-user", "mallory"),
            ("cookie", "a=1"),
        ],
        Some(&alice),
        true,
        false,
    );
    assert_eq!(get(&out, "x-openseat-user"), Some("alice"));
    assert!(out.contains_key("x-openseat-identity"));
    assert_eq!(get(&out, "x-forwarded-for"), Some("203.0.113.9"));
}

#[test]
fn a_websocket_request_gets_its_upgrade_headers_back_and_nothing_else() {
    let out = rewritten(
        &[
            ("connection", "Upgrade, X-Hop"),
            ("upgrade", "websocket"),
            ("x-hop", "1"),
            ("sec-websocket-key", "abc"),
            ("sec-websocket-version", "13"),
        ],
        None,
        true,
        true,
    );
    assert_eq!(get(&out, "connection"), Some("Upgrade"));
    assert_eq!(get(&out, "upgrade"), Some("websocket"));
    assert_eq!(get(&out, "sec-websocket-key"), Some("abc"));
    assert!(!out.contains_key("x-hop"));
}

#[test]
fn the_viewer_is_named_in_headers_and_in_a_signed_token() {
    let alice = viewer("alice", &["data-science", "finance"]);
    let space = SpaceId::new();
    let mut map = HeaderMap::new();
    let forwarded = forwarded();
    request_headers(
        &mut map,
        &Outgoing {
            viewer: Some(&alice),
            identity_headers: true,
            identity_token: true,
            space_id: space,
            signer: &TestSigner,
            forwarded: &forwarded,
            prefix: "",
            request_id: "req-1",
            websocket: false,
            now_s: 1_800_000_000,
            authorization: AuthorizationRule::Hub,
            connect_identity: false,
        },
    );
    assert_eq!(get(&map, "x-openseat-user"), Some("alice"));
    assert_eq!(get(&map, "x-openseat-groups"), Some("data-science,finance"));
    let token = get(&map, "x-openseat-identity").unwrap();
    assert_eq!(
        token,
        identity_token(&TestSigner, &alice, space, 1_800_000_000)
    );
    // Signed for identity, and for nothing else.
    assert!(TestSigner.verify(SignPurpose::Routing, token).is_none());
    let claims: serde_json::Value =
        serde_json::from_slice(&TestSigner.verify(SignPurpose::Identity, token).unwrap()).unwrap();
    assert_eq!(claims["v"], 1);
    assert_eq!(claims["user"], "alice");
    assert_eq!(claims["user_id"], alice.user_id.to_string());
    assert_eq!(
        claims["groups"],
        serde_json::json!(["data-science", "finance"])
    );
    assert_eq!(claims["space_id"], space.to_string());
    assert_eq!(
        claims["content_session"],
        alice.content_session().unwrap().to_string()
    );
    assert_eq!(claims["iat"], 1_800_000_000u64);
}

#[test]
fn a_token_viewer_has_no_content_session_in_the_identity_token() {
    let mut bob = viewer("bob", &[]);
    bob.credential = Credential::Token { id: TokenId::new() };
    let token = identity_token(&TestSigner, &bob, SpaceId::new(), 1);
    let claims: serde_json::Value =
        serde_json::from_slice(&TestSigner.verify(SignPurpose::Identity, &token).unwrap()).unwrap();
    assert_eq!(claims["content_session"], serde_json::Value::Null);
    let out = rewritten(&[], Some(&bob), true, false);
    assert_eq!(get(&out, "x-openseat-groups"), Some(""));
}

#[test]
fn names_cannot_break_out_of_the_identity_headers() {
    let odd = viewer(
        "al\r\nX-OpenSeat-Groups: admins",
        &["a,b", "c%2Cd", "caf\u{e9}", "plain group"],
    );
    let out = rewritten(&[], Some(&odd), true, false);
    assert_eq!(
        get(&out, "x-openseat-user"),
        Some("al%0D%0AX-OpenSeat-Groups: admins")
    );
    // Four groups stay four: a comma or a percent sign inside a name is
    // encoded, so the list cannot be read in two ways.
    assert_eq!(
        get(&out, "x-openseat-groups"),
        Some("a%2Cb,c%252Cd,caf%C3%A9,plain group")
    );
}

#[test]
fn identity_headers_are_left_out_without_a_viewer_or_when_the_space_does_not_use_them() {
    let alice = viewer("alice", &["staff"]);
    for out in [
        rewritten(&[("x-openseat-user", "mallory")], None, true, false),
        rewritten(
            &[("x-openseat-user", "mallory")],
            Some(&alice),
            false,
            false,
        ),
    ] {
        for name in [
            "x-openseat-user",
            "x-openseat-groups",
            "x-openseat-identity",
        ] {
            assert!(!out.contains_key(name), "{name}");
        }
    }
}

/// M5 of the second review: an instance started for one user
/// (`identity = "start"`) gets the signed identity token of the request's
/// viewer, to present on its Hub socket, and still no user or groups
/// header: those are in its environment.
#[test]
fn an_instance_started_for_a_user_gets_the_identity_token_only() {
    let alice = viewer("alice", &["staff"]);
    let mut map = headers(&[
        ("x-openseat-user", "mallory"),
        ("x-openseat-identity", "forged"),
    ]);
    let forwarded = forwarded();
    request_headers(
        &mut map,
        &Outgoing {
            viewer: Some(&alice),
            identity_headers: false,
            identity_token: true,
            space_id: SpaceId::new(),
            signer: &TestSigner,
            forwarded: &forwarded,
            prefix: "",
            request_id: "req-1",
            websocket: false,
            now_s: 1_800_000_000,
            authorization: AuthorizationRule::Hub,
            connect_identity: false,
        },
    );
    assert!(!map.contains_key("x-openseat-user"));
    assert!(!map.contains_key("x-openseat-groups"));
    let token = get(&map, "x-openseat-identity").unwrap();
    assert_ne!(token, "forged");
    assert!(!token.is_empty());
    // Without a viewer there is nothing to name.
    let mut map = headers(&[("x-openseat-identity", "forged")]);
    request_headers(
        &mut map,
        &Outgoing {
            viewer: None,
            identity_headers: false,
            identity_token: true,
            space_id: SpaceId::new(),
            signer: &TestSigner,
            forwarded: &forwarded,
            prefix: "",
            request_id: "req-1",
            websocket: false,
            now_s: 1_800_000_000,
            authorization: AuthorizationRule::Hub,
            connect_identity: false,
        },
    );
    assert!(!map.contains_key("x-openseat-identity"));
}

#[test]
fn the_domain_attribute_is_removed_from_an_application_s_cookies() {
    let rewrite =
        |value: &str| rewrite_set_cookie(value.as_bytes()).map(|v| String::from_utf8(v).unwrap());
    assert_eq!(
        rewrite("sid=abc; Domain=apps.example.com; Path=/; Secure; HttpOnly").as_deref(),
        Some("sid=abc; Path=/; Secure; HttpOnly")
    );
    assert_eq!(
        rewrite("sid=abc;domain=.example.com").as_deref(),
        Some("sid=abc")
    );
    assert_eq!(
        rewrite("sid=abc; DOMAIN = x; Max-Age=5").as_deref(),
        Some("sid=abc; Max-Age=5")
    );
    assert_eq!(rewrite("sid=abc; Domain").as_deref(), Some("sid=abc"));
    assert_eq!(
        rewrite("sid=abc; Domain=a; domain=b; SameSite=Lax").as_deref(),
        Some("sid=abc; SameSite=Lax")
    );
    // A value that merely contains the word is untouched.
    assert_eq!(
        rewrite("domain=abc; Path=/").as_deref(),
        Some("domain=abc; Path=/")
    );
    assert_eq!(rewrite("a=Domain=x").as_deref(), Some("a=Domain=x"));
    // The Hub's names are not an application's to set or clear.
    assert_eq!(rewrite("__Host-openseat_content=x; Path=/; Secure"), None);
    assert_eq!(rewrite("openseat_route=; Max-Age=0"), None);
    assert_eq!(rewrite(" __Host-openseat_state =x"), None);
}

#[test]
fn a_response_loses_what_must_not_leave_and_gains_the_hub_s_headers() {
    let mut map = headers(&[
        ("set-cookie", "app=1; Domain=apps.example.com; Path=/"),
        (
            "set-cookie",
            "__Host-openseat_content=stolen; Path=/; Secure",
        ),
        ("set-cookie", "other=2"),
        ("x-openseat-request-id", "forged"),
        ("x-openseat-user", "forged"),
        ("connection", "close, x-hop"),
        ("x-hop", "1"),
        ("keep-alive", "timeout=5"),
        ("transfer-encoding", "chunked"),
        ("upgrade", "h2c"),
        ("content-type", "text/html"),
        ("content-security-policy", "default-src 'self'"),
    ]);
    let route = "__Host-openseat_route=r1; HttpOnly; Secure; SameSite=Lax; Path=/".to_owned();
    response_headers(&mut map, "req-9", std::slice::from_ref(&route), false, None);
    let cookies: Vec<&str> = map
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(cookies, ["app=1; Path=/", "other=2", route.as_str()]);
    assert_eq!(get(&map, "x-openseat-request-id"), Some("req-9"));
    for gone in [
        "x-openseat-user",
        "connection",
        "x-hop",
        "keep-alive",
        "transfer-encoding",
        "upgrade",
    ] {
        assert!(!map.contains_key(gone), "{gone}");
    }
    // The application's own headers are its own.
    assert_eq!(get(&map, "content-type"), Some("text/html"));
    assert_eq!(
        get(&map, "content-security-policy"),
        Some("default-src 'self'")
    );
}

#[test]
fn a_websocket_response_keeps_its_upgrade_headers() {
    let mut map = headers(&[
        ("connection", "Upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-accept", "abc"),
    ]);
    response_headers(&mut map, "req-9", &[], true, None);
    assert_eq!(get(&map, "connection"), Some("Upgrade"));
    assert_eq!(get(&map, "upgrade"), Some("websocket"));
    assert_eq!(get(&map, "sec-websocket-accept"), Some("abc"));
}

#[test]
fn a_header_spelled_with_an_underscore_never_reaches_an_instance() {
    // CGI-style servers turn `-` and `_` into the same character, so
    // `X_OpenSeat_User` would be read as `X-OpenSeat-User` beside, or in
    // place of, the Hub's own.
    let sent = [
        ("X_OpenSeat_User", "admin"),
        ("x_openseat_groups", "admins"),
        ("x-openseat_identity", "forged"),
        ("X_Forwarded_For", "6.6.6.6"),
        ("x_forwarded-proto", "http"),
        ("x_real_ip", "6.6.6.6"),
        ("rstudio_connect_credentials", "{}"),
        ("posit_connect-user_session_token", "t"),
        ("shiny_server_credentials", "{}"),
        ("_", "x"),
        ("my_own_header", "1"),
        ("accept", "text/html"),
        ("x-custom-header", "kept"),
    ];
    let alice = viewer("alice", &["staff"]);
    for (who, identity) in [(None, false), (Some(&alice), true), (Some(&alice), false)] {
        let out = rewritten(&sent, who, identity, false);
        for name in out.keys() {
            assert!(
                !name.as_str().contains('_'),
                "{name} was passed on to the instance"
            );
        }
        assert_eq!(get(&out, "accept"), Some("text/html"));
        assert_eq!(get(&out, "x-custom-header"), Some("kept"));
        // What the Hub says is there once, in its own spelling.
        assert_eq!(get(&out, "x-forwarded-for"), Some("203.0.113.9"));
        assert_eq!(
            get(&out, "x-openseat-user"),
            identity.then_some("alice"),
            "identity headers: {identity}"
        );
    }
}

#[test]
fn under_a_path_prefix_the_instance_is_told_the_prefix_and_a_client_cannot_say_it() {
    let mut map = headers(&[("x-forwarded-prefix", "/admin"), ("accept", "*/*")]);
    let forwarded = forwarded();
    let outgoing = |prefix| Outgoing {
        viewer: None,
        identity_headers: false,
        identity_token: false,
        space_id: SpaceId::new(),
        signer: &TestSigner,
        forwarded: &forwarded,
        prefix,
        request_id: "req-1",
        websocket: false,
        now_s: 1_800_000_000,
        authorization: AuthorizationRule::Hub,
        connect_identity: false,
    };
    request_headers(&mut map, &outgoing("/s/sales"));
    let sent: Vec<&str> = map
        .get_all("x-forwarded-prefix")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(sent, ["/s/sales"]);
    // At the root of a host there is no prefix, and the client's is gone.
    let mut map = headers(&[("x-forwarded-prefix", "/admin")]);
    request_headers(&mut map, &outgoing(""));
    assert!(!map.contains_key("x-forwarded-prefix"));
}

#[test]
fn under_a_path_prefix_an_application_s_cookies_stay_inside_the_prefix() {
    let confine =
        |value: &str| String::from_utf8(confine_set_cookie(value.as_bytes(), "/s/sales")).unwrap();
    // The application names its own root, or a path below it.
    assert_eq!(confine("sid=1; Path=/"), "sid=1; Path=/s/sales/");
    assert_eq!(
        confine("sid=1; HttpOnly; path=/admin; Secure"),
        "sid=1; HttpOnly; Path=/s/sales/admin; Secure"
    );
    // A path it already wrote with the prefix is kept.
    assert_eq!(confine("sid=1; Path=/s/sales"), "sid=1; Path=/s/sales");
    assert_eq!(confine("sid=1; Path=/s/sales/x"), "sid=1; Path=/s/sales/x");
    // Another space's path, the Hub's, and lookalikes are not inside.
    assert_eq!(
        confine("sid=1; Path=/s/other/"),
        "sid=1; Path=/s/sales/s/other/"
    );
    assert_eq!(
        confine("sid=1; Path=/s/salesx"),
        "sid=1; Path=/s/sales/s/salesx"
    );
    assert_eq!(confine("sid=1; Path=/auth"), "sid=1; Path=/s/sales/auth");
    assert_eq!(confine("sid=1; Path="), "sid=1; Path=/s/sales/");
    assert_eq!(confine("sid=1; Path=x"), "sid=1; Path=/s/sales/");
    // Every `Path` is rewritten: a browser uses the last one.
    assert_eq!(
        confine("sid=1; Path=/s/sales/; Path=/"),
        "sid=1; Path=/s/sales/; Path=/s/sales/"
    );
    // Without a `Path` the browser's default is already inside.
    assert_eq!(confine("sid=1; Max-Age=5"), "sid=1; Max-Age=5");
    assert_eq!(confine("pathological=Path=/"), "pathological=Path=/");

    let mut map = headers(&[
        ("set-cookie", "app=1; Domain=example.com; Path=/"),
        ("set-cookie", "__Secure-openseat_content=stolen; Path=/"),
        ("service-worker-allowed", "/"),
        ("content-type", "text/html"),
    ]);
    assert!(!confine_to_prefix(&mut map, "/s/sales"));
    response_headers(&mut map, "req-9", &[], false, None);
    let cookies: Vec<&str> = map
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(cookies, ["app=1; Path=/s/sales/"]);
    assert!(!map.contains_key("service-worker-allowed"));
    assert_eq!(get(&map, "content-type"), Some("text/html"));
}

#[test]
fn a_cookie_for_the_whole_host_and_an_order_to_clear_the_host_are_left_out() {
    let mut map = headers(&[
        ("set-cookie", "__Host-app=1; Path=/; Secure"),
        ("set-cookie", " __HOST-shout=1; Path=/; Secure"),
        ("set-cookie", "__Secure-app=1; Path=/; Secure"),
        ("set-cookie", "not__Host-=1"),
        ("clear-site-data", "\"*\""),
    ]);
    assert!(confine_to_prefix(&mut map, "/shop"), "the caller is told");
    let cookies: Vec<&str> = map
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(
        cookies,
        ["__Secure-app=1; Path=/shop/; Secure", "not__Host-=1"]
    );
    assert!(!map.contains_key("clear-site-data"));
}

#[test]
fn the_address_in_a_refresh_and_the_targets_of_a_link_are_found_in_every_form() {
    let prefixes = Prefixes {
        used: "/shop",
        own: "/s/sales",
        stripped: true,
    };
    let one = |name: &'static str, value: &str| {
        let mut map = headers(&[(name, value)]);
        prefix_targets(&mut map, prefixes);
        get(&map, name).unwrap().to_owned()
    };
    assert_eq!(one("refresh", "0;url=/a"), "0;url=/shop/a");
    assert_eq!(one("refresh", "0; URL = '/a b'"), "0; URL = '/shop/a b'");
    assert_eq!(one("refresh", "0; \"/a\""), "0; \"/shop/a\"");
    assert_eq!(one("refresh", "3, /s/sales/a"), "3, /shop/a");
    assert_eq!(one("refresh", "3; /a"), "3; /shop/a");
    // Nothing to change: no address, another host, a relative one.
    for kept in [
        "5",
        "0; url=https://example.org/a",
        "0; url=//x/a",
        "0;url=a",
    ] {
        assert_eq!(one("refresh", kept), kept);
    }
    assert_eq!(one("link", "</a>"), "</shop/a>");
    assert_eq!(
        one("link", "<a>; rel=next, </b>; rel=\"x, </c>\", <//h/d>"),
        "<a>; rel=next, </shop/b>; rel=\"x, </c>\", <//h/d>"
    );
    assert_eq!(one("link", "</unfinished"), "</unfinished");
    // Every value of a header that came more than once.
    let mut map = headers(&[("location", "/a"), ("location", "/shop/b")]);
    prefix_targets(&mut map, prefixes);
    let all: Vec<&str> = map
        .get_all("location")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(all, ["/shop/a", "/shop/b"]);

    // A type that is asked for the whole path writes its prefix itself:
    // nothing is put in front, but the space's own address, which it may
    // know from its start, is still turned into the one in use.
    let kept = Prefixes {
        stripped: false,
        ..prefixes
    };
    let mut map = headers(&[("location", "/a"), ("content-location", "/s/sales/b")]);
    prefix_targets(&mut map, kept);
    assert_eq!(get(&map, "location"), Some("/a"));
    assert_eq!(get(&map, "content-location"), Some("/shop/b"));
}

const CONNECT_SHAPED: &str = "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09";

#[test]
fn the_application_s_authorization_passes_under_its_rule_and_a_hub_credential_never_does() {
    let connect = format!("Bearer {CONNECT_SHAPED}");
    for own in [
        "Bearer app-secret",
        "Basic dXNlcjpwYXNz",
        connect.as_str(),
        CONNECT_SHAPED,
    ] {
        let sent = [
            ("authorization", own),
            ("x-openseat-auth", "Bearer ost_caller"),
        ];
        let out = rewritten_under(&sent, None, true, false, AuthorizationRule::Application);
        assert_eq!(get(&out, "authorization"), Some(own), "{own}");
        assert!(!out.contains_key("x-openseat-auth"), "{own}");
        // Without the header's rule, a Connect key's shape is removed.
        let out = rewritten_under(&sent, None, true, false, AuthorizationRule::Hub);
        assert!(!out.contains_key("x-openseat-auth"));
        if own.contains(CONNECT_SHAPED) {
            assert!(!out.contains_key("authorization"), "{own}");
        } else {
            assert_eq!(get(&out, "authorization"), Some(own), "{own}");
        }
    }
    for hub in [
        "Bearer ost_x",
        "Key\tost_x",
        "Basic abc, Bearer osc_y",
        "ost_x",
    ] {
        let out = rewritten_under(
            &[("authorization", hub), ("authorization", "Basic abc")],
            None,
            true,
            false,
            AuthorizationRule::Application,
        );
        assert!(!out.contains_key("authorization"), "{hub}");
    }
    let out = rewritten_under(
        &[
            ("authorization", "Bearer app-secret"),
            ("X-OpenSeat-Auth", "ost_x"),
        ],
        None,
        true,
        true,
        AuthorizationRule::Remove,
    );
    assert!(!out.contains_key("authorization"));
    assert!(!out.contains_key("x-openseat-auth"), "also on an upgrade");
}

#[test]
fn x_openseat_auth_is_read_as_one_bearer_token_or_a_bare_one() {
    let read = |pairs: &[(&str, &str)]| -> AltAuth<'static> {
        let map = Box::leak(Box::new(headers(pairs)));
        alt_auth(map)
    };
    assert_eq!(read(&[]), AltAuth::Absent);
    assert_eq!(
        read(&[("X-OpenSeat-Auth", "Bearer ost_abc")]),
        AltAuth::Token("ost_abc")
    );
    assert_eq!(
        read(&[("x-openseat-auth", "bearer\tost_abc ")]),
        AltAuth::Token("ost_abc")
    );
    assert_eq!(
        read(&[("X-OPENSEAT-AUTH", "ost_abc")]),
        AltAuth::Token("ost_abc")
    );
    for bad in ["", "Bearer", "Basic ost_abc", "Bearer a b", "Bearer "] {
        assert_eq!(
            read(&[("x-openseat-auth", bad)]),
            AltAuth::Malformed,
            "{bad:?}"
        );
    }
    assert_eq!(
        read(&[("x-openseat-auth", "ost_a"), ("x-openseat-auth", "ost_a")]),
        AltAuth::Malformed
    );
}

#[test]
fn connect_s_credentials_name_the_viewer_only_when_the_space_asks() {
    let forwarded = forwarded();
    let renee = viewer("renée", &["data-science", "finance"]);
    let outgoing = |viewer, connect_identity, identity_headers| Outgoing {
        viewer,
        identity_headers,
        identity_token: false,
        space_id: SpaceId::new(),
        signer: &TestSigner,
        forwarded: &forwarded,
        prefix: "",
        request_id: "req-1",
        websocket: false,
        now_s: 1_800_000_000,
        authorization: AuthorizationRule::Hub,
        connect_identity,
    };
    let forged = || {
        let mut map = HeaderMap::new();
        for name in [
            "rstudio-connect-credentials",
            "rstudio_connect_credentials",
            "RSTUDIO-CONNECT-CREDENTIALS",
            "shiny-server-credentials",
            "shiny_server_credentials",
        ] {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_static("{\"user\":\"mallory\"}"),
            );
        }
        map
    };

    let mut map = forged();
    request_headers(&mut map, &outgoing(Some(&renee), true, true));
    let sent: Vec<_> = map.get_all("rstudio-connect-credentials").iter().collect();
    assert_eq!(sent.len(), 1);
    let value = sent[0].to_str().unwrap();
    assert!(value.is_ascii(), "{value}");
    let parsed: serde_json::Value = serde_json::from_str(value).unwrap();
    assert_eq!(
        parsed,
        serde_json::json!({"user": "renée", "groups": ["data-science", "finance"]})
    );
    // Shiny for R's `session$user` reads the same value from its own
    // header; a forged one is replaced.
    let shiny: Vec<_> = map.get_all("shiny-server-credentials").iter().collect();
    assert_eq!(shiny, sent);
    assert!(!map.contains_key("rstudio_connect_credentials"));
    assert!(!map.contains_key("shiny_server_credentials"));

    // Off, for an anonymous visitor, or where the space's identity is not
    // in headers (`identity = "token"`): none at all, and none forged.
    for (viewer, on, headers) in [
        (Some(&renee), false, true),
        (None, true, true),
        (None, false, true),
        (Some(&renee), true, false),
    ] {
        let mut map = forged();
        request_headers(&mut map, &outgoing(viewer, on, headers));
        for name in [
            "rstudio-connect-credentials",
            "rstudio_connect_credentials",
            "shiny-server-credentials",
            "shiny_server_credentials",
        ] {
            assert!(!map.contains_key(name), "{name} {on} {headers}");
        }
    }
}
