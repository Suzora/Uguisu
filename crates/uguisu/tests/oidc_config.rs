//! A sign-in through a provider that is set up only in part, or wrongly, stops the start.

use std::path::Path;
use std::process::Command;

fn serve(data: &Path, settings: &[(&str, &str)]) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_uguisu"));
    command
        .arg("serve")
        .env("UGUISU_DATA_DIR", data)
        // A port nothing should get to: a start that wrongly went ahead would be stopped here.
        .env("UGUISU_LISTEN", "127.0.0.1:1")
        .env_remove("UGUISU_BASE_URL")
        .env_remove("UGUISU_OIDC_ISSUER")
        .env_remove("UGUISU_OIDC_CLIENT_ID")
        .env_remove("UGUISU_OIDC_CLIENT_SECRET_FILE");
    for (name, value) in settings {
        command.env(name, value);
    }
    let output = command.output().unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// A name, the settings, and what the error has to say.
type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a str);

#[test]
fn a_wrong_setup_stops_the_start() {
    let data = tempfile::tempdir().unwrap();
    let secret = data.path().join("secret");
    std::fs::write(&secret, "s3cret\n").unwrap();
    let empty = data.path().join("empty");
    std::fs::write(&empty, "\n").unwrap();
    let secret = secret.to_str().unwrap();
    let empty = empty.to_str().unwrap();
    let base = ("UGUISU_BASE_URL", "https://archive.example");
    let issuer = ("UGUISU_OIDC_ISSUER", "https://id.example");
    let client = ("UGUISU_OIDC_CLIENT_ID", "uguisu");
    let file = ("UGUISU_OIDC_CLIENT_SECRET_FILE", secret);

    let cases: Vec<Case> = vec![
        (
            "two of three",
            vec![base, issuer, client],
            "needed together",
        ),
        (
            "no base address",
            vec![issuer, client, file],
            "UGUISU_BASE_URL",
        ),
        (
            "plain http",
            vec![
                base,
                ("UGUISU_OIDC_ISSUER", "http://id.example"),
                client,
                file,
            ],
            "https",
        ),
        (
            "empty secret",
            vec![
                base,
                issuer,
                client,
                ("UGUISU_OIDC_CLIENT_SECRET_FILE", empty),
            ],
            "is empty",
        ),
    ];
    for (case, settings, said) in cases {
        let (started, stderr) = serve(data.path(), &settings);
        assert!(!started, "{case}");
        assert!(stderr.contains(said), "{case}: {stderr}");
        // The secret never shows.
        assert!(!stderr.contains("s3cret"), "{case}: {stderr}");
    }
}
