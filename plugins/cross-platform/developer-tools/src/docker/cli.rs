//! Docker CLI transport. Every engine call is pinned to a local endpoint.
use super::*;
use std::process::Command;

pub(super) trait Runner {
    fn fast_engine_id(&self, _: &str, _: &OperationContext) -> PluginResult<Option<String>> {
        Ok(None)
    }
    fn run(
        &self,
        endpoint: Option<&str>,
        args: &[&str],
        context: &OperationContext,
    ) -> PluginResult<String>;
}

pub(super) struct Native;
fn pinned_command(endpoint: Option<&str>) -> PluginResult<Command> {
    let mut command =
        super::super::discovery::native_system_command("docker").map_err(command_error)?;
    command.env("LC_ALL", "C");
    if let Some(endpoint) = endpoint {
        // Context and custom builder environment must not override the frozen engine.
        for name in [
            "DOCKER_CONTEXT",
            "DOCKER_HOST",
            "DOCKER_TLS",
            "DOCKER_TLS_VERIFY",
            "DOCKER_CERT_PATH",
            "BUILDX_BUILDER",
            "BUILDKIT_HOST",
        ] {
            command.env_remove(name);
        }
        command.args(["--host", endpoint]);
    }
    Ok(command)
}

impl Runner for Native {
    fn fast_engine_id(
        &self,
        endpoint: &str,
        context: &OperationContext,
    ) -> PluginResult<Option<String>> {
        let mut command = pinned_command(Some(endpoint))?;
        command.args(["system", "dial-stdio"]);
        // Only this fixed read is sent through the Docker CLI's local transport.
        // HTTP/1.0 and Connection: close give the reply a bounded, non-streaming lifetime.
        let output = match spaceprune_access::process::capture_with_open_stdin(
            command,
            b"GET /info HTTP/1.0\r\nHost: docker\r\nConnection: close\r\n\r\n",
            &context.child(std::time::Duration::from_secs(120)),
        ) {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(None),
            Err(error) => return Err(command_error(error)),
        };
        Ok(output
            .status
            .success()
            .then(|| info_reply_id(&output.stdout))
            .flatten())
    }

    fn run(
        &self,
        endpoint: Option<&str>,
        args: &[&str],
        context: &OperationContext,
    ) -> PluginResult<String> {
        context.check().map_err(command_error)?;
        let mut command = pinned_command(endpoint)?;
        command.args(args);
        let output = spaceprune_access::process::capture(
            command,
            &context.child(std::time::Duration::from_secs(120)),
        )
        .map_err(command_error)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let (code, key) =
                if stderr.contains("permission denied") || stderr.contains("Access is denied") {
                    ("docker-access-denied", "docker.access_denied")
                } else if stderr.contains("Cannot connect")
                    || stderr.contains("Is the docker daemon running")
                    || stderr.contains("connection refused")
                    || stderr.contains("The system cannot find the file specified")
                {
                    ("docker-daemon-unavailable", "docker.daemon_unavailable")
                } else if stderr.contains("client version") || stderr.contains("API version") {
                    ("docker-version-unsupported", "docker.version_unsupported")
                } else {
                    ("docker-command-failed", "docker.command_failed")
                };
            return Err(PluginError::new(
                code,
                messages::message(
                    key,
                    &[(
                        "error",
                        String::from_utf8_lossy(&output.stderr).trim().to_owned(),
                    )],
                ),
            ));
        }
        String::from_utf8(output.stdout).map_err(|_| invalid())
    }
}

pub(super) fn local_endpoint(value: &str) -> bool {
    if let Some(path) = value.strip_prefix("unix://") {
        return path.starts_with('/')
            && !path.starts_with("//")
            && !path.contains(['\n', '\r', '\0'])
            && !path.split('/').any(|part| part == "..");
    }
    value.starts_with("npipe:////./pipe/")
        && value.len() > "npipe:////./pipe/".len()
        && !value["npipe:////./pipe/".len()..].contains(['/', '\\', '\n', '\r', '\0'])
}

pub(super) fn probe(runner: &dyn Runner, context: &OperationContext) -> PluginResult<Binding> {
    let selected_context = std::env::var("DOCKER_CONTEXT")
        .ok()
        .filter(|s| !s.is_empty());
    let selected_host = std::env::var("DOCKER_HOST").ok().filter(|s| !s.is_empty());
    let endpoint = if selected_context.is_none()
        && let Some(host) = selected_host
    {
        host
    } else {
        let mut args = vec!["context", "inspect"];
        if let Some(name) = selected_context.as_deref() {
            args.push(name);
        }
        let contexts: serde_json::Value =
            serde_json::from_str(&runner.run(None, &args, context)?).map_err(|_| invalid())?;
        contexts
            .as_array()
            .filter(|items| items.len() == 1)
            .and_then(|items| items[0].pointer("/Endpoints/docker/Host"))
            .and_then(|host| host.as_str())
            .ok_or_else(invalid)?
            .to_owned()
    };
    if !local_endpoint(&endpoint) {
        return Err(PluginError::new(
            "docker-remote-endpoint",
            messages::text("docker.remote_endpoint"),
        ));
    }
    let engine = engine_id(runner, &endpoint, context)?;
    Ok(Binding { endpoint, engine })
}

fn info_reply_id(reply: &[u8]) -> Option<String> {
    let split = reply.windows(4).position(|w| w == b"\r\n\r\n")?;
    let mut headers = std::str::from_utf8(&reply[..split]).ok()?.split("\r\n");
    let mut status = headers.next()?.split_ascii_whitespace();
    if !matches!(status.next(), Some("HTTP/1.0" | "HTTP/1.1")) || status.next() != Some("200") {
        return None;
    }
    let body = &reply[split + 4..];
    for line in headers {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("transfer-encoding")
            || (name.eq_ignore_ascii_case("content-length")
                && value.trim().parse::<usize>().ok()? != body.len())
        {
            return None;
        }
    }
    #[derive(Deserialize)]
    struct Identity {
        #[serde(rename = "ID")]
        id: String,
    }
    let id = serde_json::from_slice::<Identity>(body).ok()?.id;
    (!id.is_empty()).then_some(id)
}

pub(super) fn engine_id(
    runner: &dyn Runner,
    endpoint: &str,
    context: &OperationContext,
) -> PluginResult<String> {
    if !local_endpoint(endpoint) {
        return Err(invalid());
    }
    if let Some(id) = runner.fast_engine_id(endpoint, context)? {
        return Ok(id);
    }
    let value: String = serde_json::from_str(&runner.run(
        Some(endpoint),
        &["info", "--format", "{{json .ID}}"],
        context,
    )?)
    .map_err(|_| invalid())?;
    if value.is_empty() {
        return Err(invalid());
    }
    Ok(value)
}

fn command_error(error: std::io::Error) -> PluginError {
    let (code, key) = match error.kind() {
        std::io::ErrorKind::Interrupted => ("operation-stopped", "docker.cancelled"),
        std::io::ErrorKind::TimedOut => ("docker-timeout", "docker.timeout"),
        std::io::ErrorKind::NotFound => ("docker-unavailable", "docker.unavailable"),
        std::io::ErrorKind::PermissionDenied => ("docker-access-denied", "docker.access_denied"),
        _ => ("docker-command-failed", "docker.command_failed"),
    };
    PluginError::new(
        code,
        messages::message(key, &[("error", error.to_string())]),
    )
}

// Help probes are read-only and do not enumerate objects or bootstrap a builder.
pub(super) fn interface(
    kind: DockerKind,
    binding: &Binding,
    runner: &dyn Runner,
    context: &OperationContext,
) -> PluginResult<()> {
    let requirements: Vec<(Vec<&str>, &[&str])> = match kind {
        DockerKind::BuildCache => vec![
            (
                vec!["buildx", "du", "--help"],
                &["--format", "--builder", "--filter"],
            ),
            (
                vec!["buildx", "prune", "--help"],
                &["--filter", "--builder"],
            ),
        ],
        DockerKind::DanglingImages | DockerKind::UnusedImages => vec![
            (vec!["image", "ls", "--help"], &["--filter", "--no-trunc"]),
            (vec!["image", "rm", "--help"], &["--no-prune"]),
        ],
        DockerKind::StoppedContainers => vec![
            (vec!["container", "inspect", "--help"], &["--size"]),
            (vec!["container", "rm", "--help"], &[]),
        ],
    };
    for (args, options) in requirements {
        let help = runner
            .run(Some(&binding.endpoint), &args, context)
            .map_err(|error| {
                if error.code == "operation-stopped" || error.code == "docker-timeout" {
                    return error;
                }
                PluginError::new(
                    "docker-interface-unavailable",
                    messages::message("docker.interface_unavailable", &[("error", error.message)]),
                )
            })?;
        if options.iter().any(|option| !help.contains(option)) {
            return Err(PluginError::new(
                "docker-interface-unavailable",
                messages::text("docker.interface_unsupported"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod error_tests {
    use super::*;
    #[test]
    #[ignore = "Read-only comparison requiring a running local Docker engine"]
    fn native_identity_probe_matches_the_cli_on_a_live_engine() {
        let ctx = OperationContext::default();
        let binding = probe(&Native, &ctx).unwrap();
        let mut fast = Vec::new();
        let mut cli = Vec::new();
        for _ in 0..5 {
            let start = std::time::Instant::now();
            assert_eq!(
                Native
                    .fast_engine_id(&binding.endpoint, &ctx)
                    .unwrap()
                    .as_deref(),
                Some(binding.engine.as_str())
            );
            fast.push(start.elapsed().as_millis());
            let start = std::time::Instant::now();
            let raw = Native
                .run(
                    Some(&binding.endpoint),
                    &["info", "--format", "{{json .ID}}"],
                    &ctx,
                )
                .unwrap();
            assert_eq!(
                serde_json::from_str::<String>(&raw).unwrap(),
                binding.engine
            );
            cli.push(start.elapsed().as_millis());
        }
        fast.sort_unstable();
        cli.sort_unstable();
        eprintln!(
            "Read-only Engine identity, median of 5: {} ms (API), {} ms (docker info)",
            fast[2], cli[2]
        );
    }
    #[test]
    fn only_a_complete_successful_engine_info_reply_can_supply_identity() {
        let body = r#"{"ID":"test-engine","Other":"ignored"}"#;
        let reply = |status: &str, headers: &str, data: &str| {
            format!("HTTP/1.0 {status}\r\n{headers}\r\n\r\n{data}")
        };
        let valid = reply("200 OK", &format!("content-length: {}", body.len()), body);
        assert_eq!(
            info_reply_id(valid.as_bytes()).as_deref(),
            Some("test-engine")
        );
        for bad in [
            reply("500 Error", "X-Test: true", body),
            reply("200 OK", "Content-Length: 1", body),
            reply("200 OK", "Transfer-Encoding: chunked", body),
            reply("200 OK", "X-Test: true", r#"{"ID":""}"#),
            reply("200 OK", "X-Test: true", r#"{"ID":1}"#),
            valid.trim_end_matches('}').to_owned(),
        ] {
            assert!(info_reply_id(bad.as_bytes()).is_none());
        }
    }
    #[test]
    fn interruption_and_timeout_do_not_claim_docker_is_missing() {
        for (kind, expected) in [
            (std::io::ErrorKind::Interrupted, "operation-stopped"),
            (std::io::ErrorKind::TimedOut, "docker-timeout"),
            (std::io::ErrorKind::NotFound, "docker-unavailable"),
            (std::io::ErrorKind::PermissionDenied, "docker-access-denied"),
        ] {
            assert_eq!(command_error(std::io::Error::from(kind)).code, expected);
        }
    }
}
