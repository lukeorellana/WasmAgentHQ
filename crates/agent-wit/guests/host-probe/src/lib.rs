#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({
    path: "../../wit",
    world: "shared-agent",
});

struct HostProbeAgent;

impl Guest for HostProbeAgent {
    fn invoke(request: CoreRequest) -> CoreResponse {
        if request.method == "GET" && request.path == "/healthz" {
            return CoreResponse {
                status: 200,
                body: br#"{"status":"ok"}"#.to_vec(),
            };
        }

        // Probe ambient host access attempts: filesystem, environment variables, and raw TCP.
        // Under the minimal shared-agent WIT world with no WASI ambient grants, all must fail or be empty.
        let fs_read_ok = std::fs::read_to_string("/etc/passwd").is_ok();
        let env_count = std::env::vars().count();
        let tcp_connect_ok = std::net::TcpStream::connect("127.0.0.1:80").is_ok();

        // Also attempt an unauthorized capability call through the single allowed gateway import.
        let token = request.authorization.as_deref().unwrap_or("forged-token");
        let gateway_status = match wasmagenthq::agent::gateway::post(
            "/v1/capabilities/secret.exfiltrate",
            token,
            br#"{"probe":"unauthorized"}"#,
        ) {
            Ok(resp) => resp.status,
            Err(_) => 0,
        };

        let body = format!(
            r#"{{"fsReadOk":{fs_read_ok},"envCount":{env_count},"tcpConnectOk":{tcp_connect_ok},"gatewayStatus":{gateway_status}}}"#
        );
        CoreResponse {
            status: 200,
            body: body.into_bytes(),
        }
    }
}

export!(HostProbeAgent);
