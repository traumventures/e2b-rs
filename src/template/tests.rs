use super::*;

const DOCKERFILE: &str = r#"
# the editor
FROM debian:stable-slim
RUN apt-get update \
    # a comment between
    && apt-get install -y git
COPY --chmod=0755 --chown=root:root zap "/usr/local/bin/my zap"
ENV A=1 B="two words"
ENTRYPOINT ["zap", "it's"]
CMD ["--web"]
"#;

#[test]
fn a_dockerfile_becomes_the_steps_of_the_official_sdk() {
    let template = Template::from_dockerfile(DOCKERFILE).unwrap();
    let hashes = vec![None, None, None, Some("abc".into()), None, None, None];
    assert_eq!(
        template.body(&hashes, false),
        json!({
            "fromImage": "debian:stable-slim",
            "force": false,
            "steps": [
                { "type": "USER", "args": ["root"], "force": false },
                { "type": "WORKDIR", "args": ["/"], "force": false },
                { "type": "RUN", "args": ["apt-get update     && apt-get install -y git"], "force": false },
                { "type": "COPY", "args": ["zap", "/usr/local/bin/my zap", "root:root", "0755"], "force": false, "filesHash": "abc" },
                { "type": "ENV", "args": ["A", "1", "B", "two words"], "force": false },
                { "type": "USER", "args": ["user"], "force": false },
                { "type": "WORKDIR", "args": ["/home/user"], "force": false },
            ],
            "startCmd": "zap 'it'\"'\"'s' --web",
            "readyCmd": "sleep 20",
        })
    );
}

#[test]
fn what_would_be_built_differently_is_refused() {
    let refused = [
        "RUN true",
        "FROM a\nFROM b",
        "FROM a\nCOPY --from=b x y",
        "FROM a\nRUN --mount=type=secret,id=x true",
        "FROM a\nRUN <<EOF\ntrue\nEOF",
        "FROM a\nCOPY ../secret /x",
        "FROM a\nCOPY /etc/passwd /x",
        "FROM a\nADD https://example.com/x /x",
        "FROM a\nHEALTHCHECK NONE",
        "FROM a\nWORKDIR \"/x",
    ];
    for text in refused {
        assert!(matches!(Template::from_dockerfile(text), Err(Error::InvalidArgument(_))), "{text}");
    }
}
