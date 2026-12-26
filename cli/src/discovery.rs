//! Interactive server selection. DNS provides a suggestion, never a credential.
use crate::{mode, Api, Deployment};
use anyhow::{bail, ensure, Context, Result};
use reqwest::Url;
use std::io::{self, BufRead, Write};
use std::sync::mpsc;
use std::time::Duration;

const PREFIX: &str = "_magicmtn.";
const TXT: u16 = 16;

pub(crate) fn prompt(previous: &str) -> Result<Api> {
    choose(previous, io::stdin().lock(), io::stderr().lock(), lookup)
}

fn ask(input: &mut impl BufRead, output: &mut impl Write, prompt: &str) -> Result<String> {
    write!(output, "{prompt}")?;
    output.flush()?;
    let mut answer = String::new();
    ensure!(input.read_line(&mut answer)? > 0, "login cancelled");
    Ok(answer.trim().to_owned())
}

fn choose(
    previous: &str,
    mut input: impl BufRead,
    mut output: impl Write,
    query: impl FnOnce(&str) -> Result<Vec<Vec<u8>>>,
) -> Result<Api> {
    // An explicitly selected server can also be a custom API base with a path.
    // Keep it selected by default even when it is not a discoverable origin.
    let saved = previous.trim_end_matches('/') != mode::default_server();
    writeln!(output, "Where would you like to sign in?")?;
    writeln!(output, "  1. MagicMtn Cloud\n  2. MagicMtn Enterprise")?;
    let default = if saved {
        let current = Url::parse(previous)?;
        writeln!(
            output,
            "  3. {} (current)",
            current.as_str().trim_end_matches('/')
        )?;
        "3"
    } else {
        "1"
    };
    let choice = ask(&mut input, &mut output, &format!("Choice [{default}]: "))?;
    let choice = if choice.is_empty() { default } else { &choice };
    let url = match choice {
        "1" => return Api::new(mode::default_server()),
        "2" => enterprise(&mut input, &mut output, query)?,
        "3" if saved => match workspace_url(previous) {
            Ok(url) => url,
            Err(_) => return Api::new(previous),
        },
        _ => bail!("choose a listed sign-in option"),
    };
    let mut api = Api::new(url.as_str())?;
    api.deployment = Deployment::SelfHosted;
    Ok(api)
}

fn enterprise(
    input: &mut impl BufRead,
    output: &mut impl Write,
    query: impl FnOnce(&str) -> Result<Vec<Vec<u8>>>,
) -> Result<Url> {
    let value = ask(input, output, "Work email, domain, or workspace URL: ")?;
    if value.contains("://") {
        return workspace_url(&value);
    }
    let domain = work_domain(&value)?;
    let name = format!("{PREFIX}{domain}.");
    writeln!(output, "Looking up {name}")?;
    let url = match query(&name).and_then(|answers| from_txt(&domain, &answers)) {
        Ok(url) => url,
        Err(error) => {
            writeln!(
                output,
                "{error}. Check your VPN or enter the URL from your administrator."
            )?;
            let value = ask(input, output, "Workspace URL (Enter to cancel): ")?;
            ensure!(!value.is_empty(), "login cancelled");
            return workspace_url(&value);
        }
    };
    let origin = url.origin().ascii_serialization();
    let confirm = ask(input, output, &format!("Sign in to {origin}? [y/N] "))?;
    ensure!(
        matches!(confirm.to_ascii_lowercase().as_str(), "y" | "yes"),
        "login cancelled"
    );
    Ok(url)
}

fn valid_domain(name: &str) -> bool {
    name.len() <= 253
        && name.contains('.')
        && name
            .rsplit('.')
            .next()
            .is_some_and(|label| label.bytes().any(|b| b.is_ascii_alphabetic()))
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn work_domain(value: &str) -> Result<String> {
    let domain = match value.split_once('@') {
        Some((user, domain)) if !user.is_empty() && !user.contains(char::is_whitespace) => domain,
        _ => value,
    };
    ensure!(
        valid_domain(domain) && PREFIX.len() + domain.len() <= 253,
        "enter a work email or domain such as example.org"
    );
    Ok(domain.to_ascii_lowercase())
}

fn workspace_url(value: &str) -> Result<Url> {
    let invalid = "enter an HTTPS workspace URL such as https://magic.example.org";
    let url = Url::parse(value).context(invalid)?;
    // Reject URL parser repairs, userinfo, and hidden path or query components.
    let origin = value.strip_suffix('/').unwrap_or(value);
    let origin = origin.strip_suffix(":443").unwrap_or(origin);
    ensure!(
        url.scheme() == "https"
            && url.domain().is_some_and(valid_domain)
            && url.port() != Some(0)
            && url
                .origin()
                .ascii_serialization()
                .eq_ignore_ascii_case(origin),
        invalid
    );
    Ok(url)
}

fn from_txt(domain: &str, answers: &[Vec<u8>]) -> Result<Url> {
    let answer = match answers {
        [] => bail!("No Enterprise workspace found"),
        [only] => only,
        _ => bail!("Multiple workspace records found"),
    };
    // TXT RDATA consists of length-prefixed strings belonging to one record.
    let mut bytes = Vec::new();
    let mut data = answer.as_slice();
    while let Some((&len, rest)) = data.split_first() {
        let (chunk, tail) = rest
            .split_at_checked(len.into())
            .context("Invalid TXT record")?;
        bytes.extend_from_slice(chunk);
        data = tail;
    }
    let value = std::str::from_utf8(&bytes).context("Invalid TXT record")?;
    let url = workspace_url(value).context("Invalid workspace URL in DNS")?;
    let host = url.domain().context("Invalid workspace host")?;
    ensure!(
        host == domain || host.ends_with(&format!(".{domain}")),
        "The workspace returned by DNS is outside your work domain"
    );
    Ok(url)
}

fn lookup(name: &str) -> Result<Vec<Vec<u8>>> {
    // Use the OS resolver, including split DNS on corporate networks. Bound the
    // wait even when the OS is still retrying an unreachable name server.
    let (sender, receiver) = mpsc::channel();
    let owner = name.to_owned();
    std::thread::spawn(move || {
        let _ = sender.send(system_resolver::lookup(&owner, TXT));
    });
    let records = receiver
        .recv_timeout(Duration::from_secs(5))
        .context("Workspace lookup timed out")?
        .context("Workspace lookup failed")?;
    Ok(records
        .into_iter()
        .filter(|r| {
            r.rtype == TXT
                && r.class == 1
                && r.name.eq_ignore_ascii_case(name.trim_end_matches('.'))
        })
        .map(|r| r.rdata)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn txt(value: &str) -> Vec<u8> {
        // Exercise multiple character strings in a single record.
        let mut record = Vec::new();
        for chunk in value.as_bytes().chunks(16) {
            record.push(chunk.len() as u8);
            record.extend_from_slice(chunk);
        }
        record
    }

    #[test]
    fn only_the_domain_is_sent_to_the_resolver() -> Result<()> {
        let mut output = Vec::new();
        let api = choose(
            mode::default_server(),
            &b"2\nAlice+Dev@Example.TEST\nyes\n"[..],
            &mut output,
            |name| {
                assert_eq!(name, "_magicmtn.example.test.");
                Ok(vec![txt("https://magic.example.test:8443/")])
            },
        )?;
        let text = String::from_utf8(output)?;
        assert!(!text.contains("Alice"));
        assert!(text.contains("Sign in to https://magic.example.test:8443?"));
        assert_eq!(api.deployment, Deployment::SelfHosted);
        assert_eq!(api.base.as_str(), "https://magic.example.test:8443/");
        assert!(api.token.is_none());
        Ok(())
    }

    #[test]
    fn untrusted_or_ambiguous_records_cannot_select_a_server() {
        let parse = |records: &[Vec<u8>]| from_txt("example.test", records);
        let valid = txt("https://example.test:443");
        assert!(parse(std::slice::from_ref(&valid)).is_ok());
        assert!(parse(&[valid, txt("https://other.example.test")]).is_err());
        assert!(parse(&[]).is_err());
        assert!(parse(&[vec![3, 1]]).is_err());
        assert!(parse(&[vec![1, 255]]).is_err());
        for value in [
            "http://magic.example.test",
            "https://notexample.test",
            "https://example.test.other.test",
            "https://127.0.0.1",
            "https://user@magic.example.test",
            "https://magic.example.test/a/..",
            "https://magic.example.test?next=other",
            "https://magic.example.test#fragment",
            "https://magic.example.test\n",
            "https://magic.example.test:0",
        ] {
            assert!(parse(&[txt(value)]).is_err(), "{value}");
        }
    }

    #[test]
    fn invalid_input_never_reaches_dns() {
        for value in [
            "",
            "@example.test",
            "user@a@b.test",
            "no-domain",
            "a..test",
            "a.-b.example",
            "a.test.",
            "127.0.0.1",
            "x.test/abc",
            "a.test\tother",
        ] {
            assert!(work_domain(value).is_err(), "{value}");
        }
        assert!(work_domain(&format!("{}.test", "a".repeat(64))).is_err());
        assert!(work_domain(&vec!["z".repeat(61); 4].join(".")).is_err());
    }

    #[test]
    fn discovery_requires_positive_confirmation() {
        for input in [
            "2\nexample.test\nno\n",
            "2\nexample.test\n\n",
            "2\nexample.test\n",
        ] {
            assert!(
                choose(mode::default_server(), input.as_bytes(), io::sink(), |_| {
                    Ok(vec![txt("https://magic.example.test")])
                })
                .is_err()
            );
        }
    }

    #[test]
    fn failed_discovery_offers_manual_entry_without_selecting_cloud() -> Result<()> {
        let input = "2\nexample.test\nhttps://workspace.other.test\n";
        let api = choose(mode::default_server(), input.as_bytes(), io::sink(), |_| {
            bail!("DNS unavailable")
        })?;
        assert_eq!(api.base.as_str(), "https://workspace.other.test/");
        assert_eq!(api.deployment, Deployment::SelfHosted);
        for fallback in ["", "http://example.test", "https://example.test/path"] {
            let input = format!("2\nexample.test\n{fallback}\n");
            assert!(choose(
                mode::default_server(),
                input.as_bytes(),
                io::sink(),
                |_| Ok(vec![])
            )
            .is_err());
        }
        Ok(())
    }

    #[test]
    fn cloud_manual_and_remembered_targets_skip_dns() -> Result<()> {
        let previous = "https://magic.example.test/";
        let select = |answer: &str| {
            choose(previous, answer.as_bytes(), io::sink(), |_| {
                panic!("unexpected lookup")
            })
        };
        assert_eq!(select("\n")?.base.as_str(), previous);
        assert_eq!(select("1\n")?.base, Url::parse(mode::default_server())?);
        let manual = select("2\nhttps://other.example.test\n")?;
        assert_eq!(manual.base.as_str(), "https://other.example.test/");
        assert!(select("4\n").is_err());
        let custom = "https://api.example.test/v1/";
        let api = choose(custom, &b"\n"[..], io::sink(), |_| {
            panic!("unexpected lookup")
        })?;
        assert_eq!(api.base.as_str(), custom);
        Ok(())
    }
}
