//! Shared workspace administration through the signed-in user's session.
use crate::{table_cell, Api, Deployment, ShowFormat};
use anyhow::{bail, ensure, Context, Result};
use clap::{Subcommand, ValueEnum};
use reqwest::{Method, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Subcommand)]
pub(crate) enum Command {
    /// List accounts or issue a private enrollment link
    #[command(subcommand)]
    Users(Users),
    /// Inspect the workspace's sign-in and membership settings
    #[command(subcommand)]
    Policies(Policies),
}

#[derive(Subcommand)]
pub(crate) enum Users {
    /// Show users and service accounts, including disabled accounts
    List {
        #[arg(long, value_enum, default_value = "human")]
        format: ShowFormat,
    },
    /// Print a single-use invitation link to share privately with the recipient
    Invite {
        email: String,
        #[arg(long, value_enum, default_value = "viewer")]
        role: Role,
    },
}

#[derive(Clone, Copy, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    Viewer,
    Member,
    Admin,
}

#[derive(Subcommand)]
pub(crate) enum Policies {
    /// Show effective access policies
    List {
        #[arg(long, value_enum, default_value = "human")]
        format: ShowFormat,
    },
}

#[derive(Deserialize, Serialize)]
struct User {
    id: uuid::Uuid,
    email: String,
    role: String,
    enabled: bool,
    service: bool,
}

async fn request(api: &Api, path: &str, body: Option<Value>) -> Result<Value> {
    ensure!(
        api.deployment == Deployment::SelfHosted
            && api.token.is_some()
            && api.base.scheme() == "https",
        "sign in to your Enterprise workspace with `magic login` first"
    );
    let method = if body.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    let mut request = api.authenticated(api.client.request(method, api.base.join(path)?));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .context("could not reach the workspace")?;
    match response.status() {
        StatusCode::OK => Ok(response.json().await?),
        StatusCode::UNAUTHORIZED => bail!("session expired, sign in again with `magic login`"),
        StatusCode::FORBIDDEN => bail!("workspace admin access is required for this action"),
        StatusCode::NOT_FOUND => bail!("this workspace does not support CLI administration"),
        StatusCode::METHOD_NOT_ALLOWED if path == "v1/admin/users/invite" => {
            bail!("invite users through the workspace identity provider")
        }
        StatusCode::CONFLICT => bail!("a user with that email already exists"),
        StatusCode::BAD_REQUEST => bail!("invalid request, check the email address"),
        status => bail!("workspace administration request failed ({status})"),
    }
}

fn invitation(base: &Url, value: &Value) -> Result<Url> {
    let url = Url::parse(value["url"].as_str().context("missing invitation link")?)?;
    ensure!(
        url.origin() == base.origin()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/auth/enroll"
            && url.query().is_none()
            && url.fragment().is_some_and(|token| !token.is_empty()),
        "invalid workspace invitation link"
    );
    Ok(url)
}

pub(crate) async fn run(api: &Api, command: Command) -> Result<()> {
    match command {
        Command::Users(Users::List { format }) => {
            let users: Vec<User> =
                serde_json::from_value(request(api, "v1/admin/users", None).await?)?;
            if matches!(format, ShowFormat::Json) {
                println!("{}", serde_json::to_string_pretty(&users)?);
                return Ok(());
            }
            println!("{:<40} {:<8} {:<8} STATUS", "EMAIL", "ROLE", "TYPE");
            for user in users {
                println!(
                    "{:<40} {:<8} {:<8} {}",
                    table_cell(&user.email, 40),
                    table_cell(&user.role, 8),
                    if user.service { "service" } else { "user" },
                    if user.enabled { "enabled" } else { "disabled" }
                );
            }
        }
        Command::Users(Users::Invite { email, role }) => {
            let body = json!({"email": email, "role": role});
            let result = request(api, "v1/admin/users/invite", Some(body)).await?;
            println!("{}", invitation(&api.base, &result)?);
        }
        Command::Policies(Policies::List { format }) => {
            let policies = request(api, "v1/admin/policies", None).await?;
            let entries = policies.as_object().context("invalid workspace policies")?;
            if matches!(format, ShowFormat::Json) {
                println!("{}", serde_json::to_string_pretty(entries)?);
                return Ok(());
            }
            for (name, value) in entries {
                let display = match value {
                    Value::String(text) => text.clone(),
                    _ => value.to_string(),
                };
                println!("{:<24} {}", table_cell(name, 24), table_cell(&display, 80));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[tokio::test]
    async fn admin_requests_require_an_authenticated_https_workspace() {
        let mut api = Api::new("https://workspace.example.org").unwrap();
        for (deployment, token) in [
            (Deployment::SelfHosted, None),
            (Deployment::Local, Some("local")),
            (Deployment::Cloud, Some("cloud")),
        ] {
            api.deployment = deployment;
            api.token = token.map(str::to_owned);
            let error = request(&api, "v1/admin/users", None).await.unwrap_err();
            assert!(error.to_string().contains("magic login"));
        }
        api.deployment = Deployment::SelfHosted;
        api.base = Url::parse("http://workspace.example.org").unwrap();
        let error = request(&api, "v1/admin/users", None).await.unwrap_err();
        assert!(error.to_string().contains("magic login"));
    }

    #[test]
    fn invitation_uses_workspace_origin_and_enrollment_path() {
        let base = Url::parse("https://workspace.example.org").unwrap();
        for invalid in [
            "http://workspace.example.org/auth/enroll#ticket",
            "https://other.example.org/auth/enroll#ticket",
            "https://workspace.example.org/auth/enroll",
            "https://workspace.example.org/path#ticket",
            "https://user@workspace.example.org/auth/enroll#ticket",
        ] {
            assert!(invitation(&base, &json!({"url": invalid})).is_err());
        }
        let link = "https://workspace.example.org/auth/enroll#ticket";
        assert_eq!(
            invitation(&base, &json!({"url": link})).unwrap().as_str(),
            link
        );
    }

    #[test]
    fn invitation_defaults_to_viewer_and_rejects_unknown_roles() {
        let args = ["magic", "admin", "users", "invite", "alice@example.org"];
        let cli = crate::Cli::try_parse_from(args).unwrap();
        assert!(matches!(
            cli.command,
            Some(crate::Commands::Admin(Command::Users(Users::Invite {
                role: Role::Viewer,
                ..
            })))
        ));
        assert!(crate::Cli::try_parse_from(args.into_iter().chain(["--role", "owner"])).is_err());
    }
}
