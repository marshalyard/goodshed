use goodshed::config::load;

fn problems(text: &str) -> String {
    let env = |name: &str| (name == "SECRET").then(|| "s3cret".to_string());
    load(text, &env)
        .err()
        .map_or(String::new(), |e| e.to_string())
}

#[test]
fn the_example_is_a_good_config() {
    let text = include_str!("../goodshed.example.yaml");
    let config = load(text, &|_| None).unwrap();
    assert_eq!(config.listen.to_string(), "127.0.0.1:8070");
    assert!(config.password.is_none() && config.tracing.is_none());
    let nothing = "server: { listen: '127.0.0.1:1' }";
    let default = load(nothing, &|_| None).unwrap().keep_unused;
    assert_eq!(
        (config.keep_unused, default.as_secs()),
        (default, 24 * 60 * 60)
    );
    // Also with everything that is commented out.
    let all: String = text
        .lines()
        .skip_while(|line| line.starts_with('#'))
        .filter(|line| !line.starts_with("# Off"))
        .map(|line| match line.split_once("# ") {
            Some((indent, rest)) if indent.trim().is_empty() => format!("{indent}{rest}\n"),
            _ => format!("{line}\n"),
        })
        .collect();
    let config = load(&all, &|_| Some("x".into())).unwrap();
    assert_eq!(config.password.as_deref(), Some("x"));
    assert!(config.tracing.is_some());
}

#[test]
fn without_a_password_only_this_machine_can_be_served() {
    for open in [
        "{}",
        "server: { listen: '0.0.0.0:1' }",
        "server: { listen: '[::]:1' }",
    ] {
        assert!(
            problems(open).starts_with("server.password: is needed"),
            "{open}"
        );
    }
    for closed in [
        "server: { listen: '127.0.0.1:1' }",
        "server: { listen: '[::1]:1' }",
        "server: { password: '${SECRET}' }",
    ] {
        assert_eq!(problems(closed), "", "{closed}");
    }
    assert!(problems("server: { password: '' }").contains("must not be empty"));
    assert!(problems("server: { password: '${NONE}' }").contains("`NONE` is not set"));
    assert!(problems("server: { pasword: x }").contains("pasword"));
}
