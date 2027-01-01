#![cfg(unix)]
use std::{fs, process::Command};

#[test]
fn hosted_installs_publish_aggregate_phases_and_the_real_outcome() {
    for (ok, fail_hook) in [(true, false), (false, false), (false, true)] {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("package.json"),
            r#"{"name":"root","version":"1.0.0","dependencies":{"private-name":"file:./local"}}"#,
        )
        .unwrap();
        if fail_hook {
            fs::write(home.path().join("package.json"), r#"{"name":"root","version":"1.0.0","dependencies":{"private-name":"file:./local"},"scripts":{"postinstall":"exit 17"}}"#).unwrap();
        }
        if ok || fail_hook {
            fs::create_dir(home.path().join("local")).unwrap();
            fs::write(
                home.path().join("local/package.json"),
                r#"{"name":"private-name","version":"1.0.0"}"#,
            )
            .unwrap();
        }
        let install = || {
            Command::new("sh")
                .args(["-c", r#"exec 9>&1; exec "$0" install --offline >/dev/null"#])
                .arg(env!("CARGO_BIN_EXE_aube"))
                .current_dir(home.path())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", home.path())
                .env("CLX_PROTOCOL_VERSION", "1")
                .env("CLX_PROGRESS_FD", "9")
                .env("CLX_PARENT_ID", "task")
                .output()
                .unwrap()
        };
        let result = install();
        assert_eq!(result.status.success(), ok, "{result:?}");
        let text = String::from_utf8(result.stdout.clone()).unwrap();
        let events = text
            .lines()
            .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(events[0]["parent"], "task");
        assert!(events.iter().any(|e| e["unit"] == "packages"));
        assert_eq!(
            events.last().unwrap()["outcome"],
            if ok { "success" } else { "failure" }
        );
        if ok {
            assert!(
                events.iter().any(|e| e["event"] == "progress"
                    && e["done"] == 1
                    && e["total"] == 1
                    && e["unit"] == "packages"),
                "{text}"
            );
            let metrics = events.iter().rev().find_map(|e| e.get("metrics")).unwrap();
            assert_eq!(metrics["resolved"], 1, "{text}");
            for key in ["downloaded", "reused", "downloaded_bytes"] {
                assert!(metrics[key].is_u64(), "{text}");
            }
            let warm = install();
            assert!(warm.status.success(), "{warm:?}");
            let output = String::from_utf8(warm.stdout).unwrap();
            assert!(!output.contains("private-name"));
            let cached: Vec<serde_json::Value> = output
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(cached[0]["parent"], "task");
            assert_eq!(cached.last().unwrap()["result"], "cached", "{output}");
            assert!(
                cached
                    .iter()
                    .any(|event| event["metrics"]["downloaded"] == 0)
            );
            let mut phases: Vec<_> = events
                .iter()
                .filter_map(|e| e["message"].as_str())
                .filter_map(|message| message.split_whitespace().next())
                .collect();
            phases.dedup();
            assert!(
                phases.starts_with(&["resolving", "fetching", "linking"]),
                "{phases:?}"
            );
        }
        if fail_hook {
            assert!(text.contains("finalizing"), "{result:?}");
            assert!(!text.contains("installed"));
        }
        assert!(!text.contains("private-name"));
    }
}
