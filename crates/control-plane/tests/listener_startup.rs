use std::process::Command;

#[test]
fn retirement_ignores_unused_listener_configuration() {
    let run = |retire: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wasmagenthq-control-plane"));
        command
            .env_clear()
            .env("DATABASE_URL", "not-a-postgres-url")
            .env("TASK_TOKEN_SECRET", "01234567890123456789012345678901")
            .env("AGENT_SERVICE_ACCOUNT", "agent")
            .env("CAPABILITY_GATEWAY_URL", "http://gateway")
            .env("BIND_ADDR", "127.0.0.1:8080")
            .env("RUNTIME_ADMISSION_BIND_ADDR", "127.0.0.1:8080");
        if retire {
            command.args(["--retire-runtime", "wa-test"]);
        }

        let output = command.output().unwrap();
        assert!(!output.status.success());
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    assert!(run(false).contains("listener port collision"));
    let error = run(true);
    assert!(error.contains("connect to PostgreSQL"), "{error}");
    assert!(!error.contains("listener port collision"), "{error}");
}
