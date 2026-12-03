//! The addresses of each template's service, and how its calls are
//! written.

use openseat_store::model::Integration;
use openseat_types::api::integrations::Template;
use reqwest::Url;

/// GitHub's web host, where users authorize.
pub const GITHUB_WEB: &str = "https://github.com";
/// GitHub's API host.
pub const GITHUB_API: &str = "https://api.github.com";

/// Where the templates' services are, beyond what an integration says.
#[derive(Clone, Debug)]
pub struct Places {
    pub github_web: String,
    pub github_api: String,
    /// `integrations.download_hosts.github`.
    pub github_download_hosts: Vec<String>,
    /// `integrations.download_hosts.gitlab`.
    pub gitlab_download_hosts: Vec<String>,
}

impl Default for Places {
    fn default() -> Self {
        Places {
            github_web: GITHUB_WEB.to_owned(),
            github_api: GITHUB_API.to_owned(),
            github_download_hosts: vec!["codeload.github.com".to_owned()],
            gitlab_download_hosts: Vec::new(),
        }
    }
}

/// How a service wants the client to prove itself at its token endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientAuth {
    /// `client_id` and `client_secret` in the form.
    Body,
    /// HTTP Basic.
    Basic,
}

/// How the service of an integration is reached.
#[derive(Clone, Debug)]
pub struct Service {
    pub template: Template,
    pub authorize: Url,
    pub token: Url,
    /// Where the account is read.
    pub userinfo: Option<Url>,
    pub revoke: Option<Url>,
    /// The API's base, where tokens go.
    pub api: Url,
    pub account_id_field: String,
    pub account_name_field: String,
    pub client_auth: ClientAuth,
    /// The hosts a download may be redirected to.
    pub download_hosts: Vec<String>,
}

fn parse(text: &str, what: &str) -> Result<Url, String> {
    let url = Url::parse(text).map_err(|_| format!("the {what} `{text}` is not a URL"))?;
    if url.scheme() != "https" {
        return Err(format!("the {what} `{text}` must begin with https://"));
    }
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(format!("the {what} `{text}` must name a host and no user"));
    }
    Ok(url)
}

/// `base` with `rest` appended to its path.
pub fn join(base: &Url, rest: &str) -> Url {
    let mut text = base.as_str().trim_end_matches('/').to_owned();
    text.push_str(rest);
    Url::parse(&text).unwrap_or_else(|_| base.clone())
}

impl Service {
    /// The service of an integration as stored.
    pub fn of(integration: &Integration, places: &Places) -> Result<Service, String> {
        match integration.template {
            Template::Github => {
                let web = parse(&places.github_web, "GitHub address")?;
                let api = parse(&places.github_api, "GitHub API address")?;
                Ok(Service {
                    template: Template::Github,
                    authorize: join(&web, "/login/oauth/authorize"),
                    token: join(&web, "/login/oauth/access_token"),
                    userinfo: Some(join(&api, "/user")),
                    revoke: Some(join(
                        &api,
                        &format!(
                            "/applications/{}/token",
                            encode_component(&integration.client_id)
                        ),
                    )),
                    api,
                    account_id_field: "id".to_owned(),
                    account_name_field: "login".to_owned(),
                    client_auth: ClientAuth::Body,
                    download_hosts: places.github_download_hosts.clone(),
                })
            }
            Template::Gitlab => {
                let base = integration
                    .base_url
                    .as_deref()
                    .ok_or("a gitlab integration needs `base_url`")?;
                let base = parse(base, "base_url")?;
                let mut download_hosts = places.gitlab_download_hosts.clone();
                if let Some(host) = base.host_str() {
                    download_hosts.push(host.to_ascii_lowercase());
                }
                Ok(Service {
                    template: Template::Gitlab,
                    authorize: join(&base, "/oauth/authorize"),
                    token: join(&base, "/oauth/token"),
                    userinfo: Some(join(&base, "/api/v4/user")),
                    revoke: Some(join(&base, "/oauth/revoke")),
                    api: join(&base, "/api/v4"),
                    account_id_field: "id".to_owned(),
                    account_name_field: "username".to_owned(),
                    client_auth: ClientAuth::Body,
                    download_hosts,
                })
            }
            Template::Oauth2 => {
                let e = integration
                    .endpoints
                    .as_ref()
                    .ok_or("an oauth2 integration needs its endpoints")?;
                let token = parse(&e.token_url, "token_url")?;
                Ok(Service {
                    template: Template::Oauth2,
                    authorize: parse(&e.authorize_url, "authorize_url")?,
                    userinfo: e
                        .userinfo_url
                        .as_deref()
                        .map(|u| parse(u, "userinfo_url"))
                        .transpose()?,
                    revoke: e
                        .revoke_url
                        .as_deref()
                        .map(|u| parse(u, "revoke_url"))
                        .transpose()?,
                    api: token.clone(),
                    token,
                    account_id_field: e.account_id_field.clone().unwrap_or_else(|| "sub".into()),
                    account_name_field: e
                        .account_name_field
                        .clone()
                        .unwrap_or_else(|| "preferred_username".into()),
                    client_auth: ClientAuth::Basic,
                    download_hosts: Vec::new(),
                })
            }
        }
    }

    /// The address the user's browser is sent to.
    pub fn authorize_url(
        &self,
        client_id: &str,
        redirect_uri: &str,
        scopes: &[String],
        state: &str,
        challenge: &str,
    ) -> Url {
        let mut url = self.authorize.clone();
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("response_type", "code")
                .append_pair("client_id", client_id)
                .append_pair("redirect_uri", redirect_uri);
            if !scopes.is_empty() {
                q.append_pair("scope", &scopes.join(" "));
            }
            q.append_pair("state", state)
                .append_pair("code_challenge", challenge)
                .append_pair("code_challenge_method", "S256");
        }
        url
    }

    /// The origin of the authorization page, for the account page's
    /// `form-action`.
    pub fn authorize_origin(&self) -> String {
        crate::http::shown(&self.authorize)
    }

    /// The commit of a branch, at `{api}/repos/{repo}/git/ref/heads/{ref}`
    /// (GitHub) or `{api}/projects/{repo}/repository/branches/{ref}`
    /// (GitLab).
    pub fn branch_url(&self, repository: &str, git_ref: &str) -> Url {
        match self.template {
            Template::Gitlab => join(
                &self.api,
                &format!(
                    "/projects/{}/repository/branches/{}",
                    encode_component(repository),
                    encode_component(git_ref)
                ),
            ),
            _ => join(
                &self.api,
                &format!(
                    "/repos/{}/git/ref/heads/{}",
                    encode_path(repository),
                    encode_path(git_ref)
                ),
            ),
        }
    }

    pub fn tag_url(&self, repository: &str, git_ref: &str) -> Url {
        match self.template {
            Template::Gitlab => join(
                &self.api,
                &format!(
                    "/projects/{}/repository/tags/{}",
                    encode_component(repository),
                    encode_component(git_ref)
                ),
            ),
            _ => join(
                &self.api,
                &format!(
                    "/repos/{}/git/ref/tags/{}",
                    encode_path(repository),
                    encode_path(git_ref)
                ),
            ),
        }
    }

    /// GitHub: the tag object an annotated tag's ref points to.
    pub fn tag_object_url(&self, repository: &str, sha: &str) -> Url {
        join(
            &self.api,
            &format!(
                "/repos/{}/git/tags/{}",
                encode_path(repository),
                encode_component(sha)
            ),
        )
    }

    /// The archive of a commit: the whole repository on GitHub, only
    /// `path` on GitLab.
    pub fn archive_url(&self, repository: &str, commit: &str, path: &str) -> Url {
        match self.template {
            Template::Gitlab => {
                let mut url = join(
                    &self.api,
                    &format!(
                        "/projects/{}/repository/archive.tar.gz",
                        encode_component(repository)
                    ),
                );
                {
                    let mut q = url.query_pairs_mut();
                    q.append_pair("sha", commit);
                    if path != "." {
                        q.append_pair("path", path);
                    }
                }
                url
            }
            _ => join(
                &self.api,
                &format!(
                    "/repos/{}/tarball/{}",
                    encode_path(repository),
                    encode_component(commit)
                ),
            ),
        }
    }

    /// Every host the integration's calls go to, before any redirect.
    pub fn hosts(&self) -> Vec<String> {
        let mut hosts: Vec<String> = [
            Some(&self.authorize),
            Some(&self.token),
            self.userinfo.as_ref(),
            self.revoke.as_ref(),
            Some(&self.api),
        ]
        .into_iter()
        .flatten()
        .filter_map(|u| u.host_str().map(str::to_ascii_lowercase))
        .collect();
        hosts.sort();
        hosts.dedup();
        hosts
    }
}

/// Percent-encodes everything but the unreserved characters of RFC 3986,
/// `/` included.
pub fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// As [`encode_component`], keeping `/` between segments.
pub fn encode_path(text: &str) -> String {
    text.split('/')
        .map(encode_component)
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::api::integrations::{Endpoints, IntegrationKind};
    use openseat_types::id::IntegrationId;

    fn integration(template: Template) -> Integration {
        Integration {
            id: IntegrationId::new(),
            created_at: 0,
            updated_at: 0,
            revision: 1,
            name: "x".into(),
            display_name: "X".into(),
            template,
            kind: IntegrationKind::User,
            base_url: Some("https://gitlab.example.com/".into()),
            endpoints: Some(Endpoints {
                authorize_url: "https://id.example.com/authorize".into(),
                token_url: "https://id.example.com/token".into(),
                userinfo_url: Some("https://id.example.com/me".into()),
                revoke_url: None,
                account_id_field: None,
                account_name_field: Some("email".into()),
            }),
            client_id: "Iv1 abc".into(),
            client_secret_key_id: "1".into(),
            client_secret_ciphertext: vec![],
            scopes: vec!["repo".into()],
        }
    }

    #[test]
    fn encoding_keeps_only_unreserved_characters() {
        assert_eq!(encode_component("a-b.c_d~e"), "a-b.c_d~e");
        assert_eq!(encode_component("group/sub/p"), "group%2Fsub%2Fp");
        assert_eq!(encode_component("a b?c#d&e=f%"), "a%20b%3Fc%23d%26e%3Df%25");
        assert_eq!(encode_component("é"), "%C3%A9");
        assert_eq!(encode_path("release/1.2"), "release/1.2");
        assert_eq!(encode_path("a b/c?"), "a%20b/c%3F");
    }

    #[test]
    fn github_addresses() {
        let s = Service::of(&integration(Template::Github), &Places::default()).unwrap();
        assert_eq!(
            s.token.as_str(),
            "https://github.com/login/oauth/access_token"
        );
        assert_eq!(
            s.userinfo.as_ref().unwrap().as_str(),
            "https://api.github.com/user"
        );
        assert_eq!(
            s.revoke.as_ref().unwrap().as_str(),
            "https://api.github.com/applications/Iv1%20abc/token"
        );
        assert_eq!(
            s.branch_url("acme/app", "release/1.2").as_str(),
            "https://api.github.com/repos/acme/app/git/ref/heads/release/1.2"
        );
        assert_eq!(
            s.tag_url("acme/app", "v1").as_str(),
            "https://api.github.com/repos/acme/app/git/ref/tags/v1"
        );
        assert_eq!(
            s.archive_url("acme/app", "abc123", "apps/x").as_str(),
            "https://api.github.com/repos/acme/app/tarball/abc123"
        );
        assert_eq!(s.download_hosts, vec!["codeload.github.com".to_owned()]);
        assert_eq!(
            s.hosts(),
            vec!["api.github.com".to_owned(), "github.com".to_owned()]
        );
        let url = s.authorize_url(
            "Iv1 abc",
            "https://hub.example.com/auth/integrations/github/callback",
            &["repo".into(), "read:user".into()],
            "st&ate",
            "chal",
        );
        assert_eq!(
            url.as_str(),
            "https://github.com/login/oauth/authorize?response_type=code&client_id=Iv1+abc\
             &redirect_uri=https%3A%2F%2Fhub.example.com%2Fauth%2Fintegrations%2Fgithub%2Fcallback\
             &scope=repo+read%3Auser&state=st%26ate&code_challenge=chal&code_challenge_method=S256"
        );
    }

    #[test]
    fn gitlab_addresses_are_under_its_base_url() {
        let places = Places {
            gitlab_download_hosts: vec!["cdn.example.com".into()],
            ..Places::default()
        };
        let s = Service::of(&integration(Template::Gitlab), &places).unwrap();
        assert_eq!(
            s.authorize.as_str(),
            "https://gitlab.example.com/oauth/authorize"
        );
        assert_eq!(
            s.branch_url("group/sub/p", "feature/x").as_str(),
            "https://gitlab.example.com/api/v4/projects/group%2Fsub%2Fp/repository/branches/feature%2Fx"
        );
        assert_eq!(
            s.tag_url("g/p", "v1").as_str(),
            "https://gitlab.example.com/api/v4/projects/g%2Fp/repository/tags/v1"
        );
        assert_eq!(
            s.archive_url("g/p", "abc", "apps/sales").as_str(),
            "https://gitlab.example.com/api/v4/projects/g%2Fp/repository/archive.tar.gz?sha=abc&path=apps%2Fsales"
        );
        assert_eq!(
            s.archive_url("g/p", "abc", ".").as_str(),
            "https://gitlab.example.com/api/v4/projects/g%2Fp/repository/archive.tar.gz?sha=abc"
        );
        assert_eq!(
            s.download_hosts,
            vec![
                "cdn.example.com".to_owned(),
                "gitlab.example.com".to_owned()
            ]
        );
        let mut bad = integration(Template::Gitlab);
        bad.base_url = Some("http://gitlab.example.com".into());
        assert!(Service::of(&bad, &places).is_err());
    }

    #[test]
    fn oauth2_uses_the_given_endpoints() {
        let s = Service::of(&integration(Template::Oauth2), &Places::default()).unwrap();
        assert_eq!(s.token.as_str(), "https://id.example.com/token");
        assert_eq!(s.account_id_field, "sub");
        assert_eq!(s.account_name_field, "email");
        assert_eq!(s.client_auth, ClientAuth::Basic);
        assert!(s.revoke.is_none());
        assert_eq!(s.hosts(), vec!["id.example.com".to_owned()]);
    }

    #[test]
    fn every_part_is_encoded_where_it_needs_to_be() {
        // The rules of a source allow none of these characters; the
        // addresses encode them all the same.
        let gh = Service::of(&integration(Template::Github), &Places::default()).unwrap();
        assert_eq!(
            gh.branch_url("ac me/x%y", "a#b?c/d e").as_str(),
            "https://api.github.com/repos/ac%20me/x%25y/git/ref/heads/a%23b%3Fc/d%20e"
        );
        assert_eq!(
            gh.tag_url("a/b", "v1+2&x").as_str(),
            "https://api.github.com/repos/a/b/git/ref/tags/v1%2B2%26x"
        );
        assert_eq!(
            gh.tag_object_url("a/b", "ab/cd").as_str(),
            "https://api.github.com/repos/a/b/git/tags/ab%2Fcd"
        );
        assert_eq!(
            gh.archive_url("a/b", "c?d", "x").as_str(),
            "https://api.github.com/repos/a/b/tarball/c%3Fd"
        );
        let gl = Service::of(&integration(Template::Gitlab), &Places::default()).unwrap();
        assert_eq!(
            gl.branch_url("g/s p/q#", "rel/1 2").as_str(),
            "https://gitlab.example.com/api/v4/projects/g%2Fs%20p%2Fq%23/repository/branches/rel%2F1%202"
        );
        assert_eq!(
            gl.tag_url("g/p", "v1?x").as_str(),
            "https://gitlab.example.com/api/v4/projects/g%2Fp/repository/tags/v1%3Fx"
        );
        assert_eq!(
            gl.archive_url("g/p", "abc", "a b/c&d").as_str(),
            "https://gitlab.example.com/api/v4/projects/g%2Fp/repository/archive.tar.gz?sha=abc&path=a+b%2Fc%26d"
        );
    }
}
