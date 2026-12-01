//! Session-unit content for real: Shiny for Python over a WebSocket that
//! survives nothing less than its instance, and Streamlit behind its
//! Unix-socket wrapper.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.

mod common;

use common::{ADMIN_PASSWORD, Hub, Jar, project};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const SHINY: &str = "shiny-fixture";
const STREAMLIT: &str = "streamlit-fixture";

/// Opens the Shiny application's WebSocket as a browser with these
/// cookies would, starts a session and returns the text the application
/// computed.
fn computed_by_shiny(hub: &Hub, jar: &Jar) -> String {
    let host = hub.space_host(SHINY);
    let port = hub.port;
    let cookie = jar.header();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async move {
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut request = format!("ws://{host}/websocket/")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Cookie", cookie.parse().unwrap());
        // A browser names the page's origin, and the proxy checks it.
        request
            .headers_mut()
            .insert("Origin", format!("http://{host}").parse().unwrap());
        let (mut socket, response) = tokio_tungstenite::client_async(request, stream)
            .await
            .expect("the WebSocket opens through the proxy");
        assert_eq!(response.status(), 101);
        // What the browser's Shiny client sends first: the inputs, and
        // that the output is on the page.
        let init = serde_json::json!({
            "method": "init",
            "data": { "n": 6, ".clientdata_output_answer_hidden": false }
        });
        socket
            .send(Message::Text(init.to_string().into()))
            .await
            .unwrap();
        let mut seen = Vec::new();
        let reading = async {
            while let Some(message) = socket.next().await {
                let Ok(Message::Text(text)) = message else {
                    continue;
                };
                let text = text.to_string();
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
                    && let Some(answer) = value["values"]["answer"].as_str()
                {
                    return Some(answer.to_owned());
                }
                seen.push(text);
            }
            None
        };
        let answer = tokio::time::timeout(Duration::from_secs(30), reading)
            .await
            .unwrap_or(None);
        answer.unwrap_or_else(|| panic!("the application sent no computed value; it sent {seen:?}"))
    })
}

fn deploy(hub: &Hub, fixture: &str, space: &str) {
    let dir = project(hub, fixture, space);
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    let project_file = std::fs::read_to_string(dir.join("openseat.toml")).unwrap();
    assert!(
        project_file.contains(&format!("type = \"{fixture}\"")),
        "{project_file}"
    );
    let deployed = hub.cli("admin", Some(&dir), &["deploy"], None).ok();
    let url = format!("http://{}/", hub.space_host(space));
    assert!(deployed.stdout.contains(&url), "{}", deployed.all());
}

fn ready_instances(hub: &Hub, space: &str, token: &str) -> Vec<String> {
    let instances = hub
        .api(
            "GET",
            &format!("/api/v1/spaces/{space}/instances"),
            Some(token),
            None,
        )
        .json();
    instances["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["state"] == "ready")
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn shiny_and_streamlit_serve_sessions_and_a_session_survives_a_hub_restart() {
    let mut hub = Hub::new();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let token = hub.token("admin");
    let hub_jar = hub.browser_sign_in("admin", ADMIN_PASSWORD);

    // --- G-1, Shiny for Python: the page, then a value over the WebSocket ---
    deploy(&hub, "shiny-python", SHINY);
    let (page, jar) = hub.open_space(SHINY, "/", &hub_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("shiny"), "{}", page.text());
    // The first request began a session: the browser is kept on its instance.
    assert!(jar.has("openseat_route"), "{:?}", page.headers);
    assert_eq!(computed_by_shiny(&hub, &jar), "computed:42");
    // A WebSocket from another site's page is refused.
    let foreign = hub.space(
        SHINY,
        "GET",
        "/websocket/",
        &[
            ("Cookie", &jar.header()),
            ("Origin", "https://evil.example.com"),
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
    );
    assert_eq!(foreign.status, 403, "{}", foreign.text());

    // --- G-6: the Hub is killed with the session open ---
    let before = ready_instances(&hub, SHINY, &token);
    assert_eq!(before.len(), 1);
    hub.kill();
    hub.start();
    let after = hub.wait_for(
        "the instance to be adopted",
        Duration::from_secs(60),
        || {
            let ready = ready_instances(&hub, SHINY, &token);
            (!ready.is_empty()).then_some(ready)
        },
    );
    assert_eq!(
        after, before,
        "the same instance serves the returning browser"
    );
    // The returning browser: the same cookies, the same instance, and the
    // application answers on a new WebSocket.
    let cookie = jar.header();
    let returned = hub.space(
        SHINY,
        "GET",
        "/",
        &[("Accept", "text/html"), ("Cookie", &cookie)],
    );
    assert_eq!(returned.status, 200, "{}", returned.text());
    assert_eq!(computed_by_shiny(&hub, &jar), "computed:42");
    assert_eq!(ready_instances(&hub, SHINY, &token), before);

    // --- G-1, Streamlit: the page and the health endpoint, through the
    // wrapper that makes it listen on the instance's Unix socket ---
    deploy(&hub, "streamlit", STREAMLIT);
    let (page, jar) = hub.open_space(STREAMLIT, "/", &hub_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(
        page.text().to_lowercase().contains("streamlit"),
        "{}",
        page.text()
    );
    let cookie = jar.header();
    let health = hub.space(STREAMLIT, "GET", "/_stcore/health", &[("Cookie", &cookie)]);
    assert_eq!(health.status, 200, "{}", health.text());
    assert_eq!(health.text().trim(), "ok");
    let status = hub
        .cli("admin", None, &["status", "--space", STREAMLIT], None)
        .ok();
    assert!(status.stdout.contains("serving"), "{}", status.stdout);
    // The build put the launch script into every Python environment,
    // whatever the type of the space that built it: environments are
    // shared by their lockfile.
    let environments: Vec<_> = std::fs::read_dir(hub.data_dir().join("envs"))
        .unwrap()
        .flatten()
        .map(|env| env.path())
        .filter(|env| env.join("bin/python").exists())
        .collect();
    assert_eq!(environments.len(), 2, "{environments:?}");
    for env in environments {
        let script = std::fs::read_to_string(env.join("openseat/run-streamlit.py")).unwrap();
        assert_eq!(script, openseat_content::RUN_STREAMLIT.text);
        // And the finished tree is read-only, script included.
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(env.join("openseat/run-streamlit.py"))
                .unwrap()
                .permissions(),
        );
        assert_eq!(mode & 0o222, 0, "{mode:o}");
    }
}
