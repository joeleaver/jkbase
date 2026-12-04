use super::super::parse::parse;
use super::*;

/// Parse `text` and run `f` on the scanned Dockerfile.
fn with<T>(text: &str, f: impl FnOnce(Result<Dockerfile<'_>>) -> T) -> T {
    let parsed = parse(text).unwrap_or_else(|e| panic!("{text:?}: {e:#}"));
    f(Dockerfile::new(&parsed.instructions, parsed.escape))
}

fn images(text: &str, target: &str) -> Vec<(String, Option<String>)> {
    with(text, |d| {
        let d = d.unwrap();
        let t = d.stage_named(target).unwrap_or(d.stages.len() - 1);
        d.external_images(&[t])
            .unwrap()
            .into_iter()
            .map(|i| (i.reference, i.platform))
            .collect()
    })
}

fn img(r: &str) -> (String, Option<String>) {
    (r.to_string(), None)
}

fn add_error(text: &str) -> Option<String> {
    with(text, |d| {
        d.unwrap().reject_remote_add().err().map(|e| e.to_string())
    })
}

#[test]
fn stages_have_names_bases_and_lines() {
    with(
        "FROM rust:1 AS Build\nRUN cargo build\nFROM build as test\nFROM scratch\nCOPY --from=build /a /a\n",
        |d| {
            let d = d.unwrap();
            assert_eq!(d.stages.len(), 3);
            assert_eq!(d.stages[0].name.as_deref(), Some("build"));
            assert_eq!(d.stages[0].base, Base::Image("rust:1".into()));
            assert_eq!(d.stages[0].body.len(), 1);
            assert_eq!(d.stages[1].base, Base::Stage(0));
            assert_eq!(d.stages[2].base, Base::Scratch);
            assert_eq!(d.stage_named("BUILD"), Some(0));
            assert_eq!(d.stage_named("Test"), Some(1));
            assert_eq!(d.stage_named("nope"), None);
        },
    );
}

#[test]
fn from_is_expanded_with_global_arg_defaults() {
    let text = "\
ARG REGISTRY=docker.io
ARG TAG=\"1.80\"
ARG IMG=${REGISTRY}/library/rust:${TAG}
FROM $IMG AS deps
FROM ${REGISTRY}/alpine:${MISSING:-3.20}
";
    assert_eq!(
        images(text, "deps"),
        vec![img("docker.io/library/rust:1.80")]
    );
    assert_eq!(images(text, "_last"), vec![img("docker.io/alpine:3.20")]);
}

#[test]
fn a_from_whose_image_the_build_cant_know_is_refused() {
    let err = with("ARG BASE\nFROM $BASE\n", |d| d.unwrap_err().to_string());
    assert_eq!(
        err,
        "line 2: `FROM $BASE`: no default for BASE; give the ARG a default before the first FROM"
    );
    let err = with("FROM ${NOT_DECLARED}\n", |d| d.unwrap_err().to_string());
    assert!(err.contains("no default for NOT_DECLARED"), "{err}");
    let err = with("ARG E=\"\"\nFROM $E\n", |d| d.unwrap_err().to_string());
    assert_eq!(err, "line 2: `FROM $E` names no image");
    let err = with("FROM ${BASE#x}\n", |d| d.unwrap_err().to_string());
    assert!(err.contains("can't evaluate"), "{err}");
    let err = with("RUN x\n", |d| d.unwrap_err().to_string());
    assert!(err.contains("no FROM"), "{err}");
    let err = with("FROM a b c d\n", |d| d.unwrap_err().to_string());
    assert!(err.contains("is not `FROM"), "{err}");
}

#[test]
fn an_arg_declared_inside_a_stage_does_not_reach_a_later_from() {
    // Only ARGs before the first FROM are in FROM's scope; an undeclared name there is empty.
    let text = "FROM alpine\nARG V=3\nFROM debian:${V:-12}\n";
    assert_eq!(images(text, "_last"), vec![img("debian:12")]);
}

#[test]
fn platform_flags_are_expanded_and_kept_with_the_image() {
    let text = "\
ARG P=linux/arm64
FROM --platform=$BUILDPLATFORM golang:1.23 AS build
FROM --platform=${P} alpine AS run
COPY --from=build /out /out
";
    let got = images(text, "run");
    let build = Scope::global().expand("$BUILDPLATFORM").unwrap();
    assert_eq!(
        got,
        vec![
            ("alpine".to_string(), Some("linux/arm64".to_string())),
            ("golang:1.23".to_string(), Some(build)),
        ]
    );
}

#[test]
fn only_the_stages_a_target_reaches_contribute_images() {
    let text = "\
FROM node:22 AS deps
RUN npm ci
FROM python:3 AS unrelated
FROM deps AS build
RUN npm run build
FROM nginx AS final
COPY --from=build /app/dist /usr/share/nginx/html
";
    assert_eq!(images(text, "deps"), vec![img("node:22")]);
    assert_eq!(images(text, "final"), vec![img("nginx"), img("node:22")]);
    with(text, |d| {
        let d = d.unwrap();
        let both = d.external_images(&[0, 3]).unwrap();
        assert_eq!(both.len(), 2, "deduplicated: {both:?}");
    });
}

#[test]
fn copy_from_resolves_stage_names_indexes_and_images() {
    let text = "\
FROM busybox AS zero
FROM alpine AS one
COPY --from=0 /a /a
COPY --from=ZERO /b /b
COPY --from=ghcr.io/acme/tool:2 /c /c
COPY --from=later /d /d
FROM debian AS later
";
    // `later` is not an earlier stage at that point, so it names an image (as in buildah).
    assert_eq!(
        images(text, "one"),
        vec![
            img("alpine"),
            img("busybox"),
            img("ghcr.io/acme/tool:2"),
            img("later"),
        ]
    );
}

#[test]
fn copy_from_an_index_that_is_not_earlier_names_an_image() {
    let text = "FROM alpine\nCOPY --from=5 /a /a\n";
    assert_eq!(images(text, "_last"), vec![img("5"), img("alpine")]);
}

#[test]
fn run_mount_from_and_variables_in_from_are_followed() {
    let text = "\
ARG TOOLS=ghcr.io/acme/tools:1
FROM alpine AS cache
FROM debian AS app
ARG TOOLS
ENV STAGE=cache
RUN --mount=type=bind,from=${TOOLS},target=/t --mount=type=cache,target=/c,from=$STAGE make
";
    assert_eq!(
        images(text, "app"),
        vec![img("alpine"), img("debian"), img("ghcr.io/acme/tools:1")]
    );
}

#[test]
fn a_from_reference_the_build_cant_know_is_refused() {
    let text = "FROM alpine\nCOPY --from=$SOMETHING /a /a\n";
    let err = with(text, |d| {
        d.unwrap().external_images(&[0]).unwrap_err().to_string()
    });
    assert!(
        err.starts_with("line 2: `COPY --from=$SOMETHING /a /a`"),
        "{err}"
    );
}

#[test]
fn env_inherits_through_parent_stages() {
    let text = "\
FROM alpine AS a
ARG V=1
ENV SRC=img:$V
FROM a AS b
COPY --from=$SRC /x /x
";
    assert_eq!(images(text, "b"), vec![img("alpine"), img("img:1")]);
}

#[test]
fn remote_add_is_refused_in_every_stage_and_form() {
    let cases = [
        "FROM a\nADD https://example.com/x.tgz /x\n",
        "FROM a\nADD --checksum=sha256:00 http://e/x /x\n",
        "FROM a\nADD [\"https://e/x\", \"/x\"]\n",
        "FROM a\nADD git@github.com:acme/repo.git /src\n",
        "FROM a\nADD https://github.com/acme/repo.git#v1 /src\n",
        "FROM a\nADD local.txt FTP://host/f /dst/\n",
        "FROM a AS one\nFROM b AS two\nADD https://e/x /x\n",
        "ARG U=https://e/x\nFROM a\nARG U\nADD $U /x\n",
        "FROM a\nARG U=https://e/x\nADD ${U} /x\n",
        "FROM a AS base\nENV U=https://e/x\nFROM base\nADD $U /x\n",
        "FROM a\nadd \"https://e/x\" /x\n",
        // Quotes and escapes are removed before the source is classified, as buildah does.
        "FROM a\nADD https\\://e/x /x\n",
        "FROM a\nADD htt\"ps\"://e/x /x\n",
        "FROM a\nADD 'https://e/x' /x\n",
        "# escape=`\nFROM a\nADD https\\://e/x /x\n",
        "FROM a\nENV U=https\\://e/x\nADD $U /x\n",
        "FROM a\nENV U=\"https://e/x\" V=1\nADD $U /x\n",
        "FROM a\nENV U https://e/x\nADD $U /x\n",
        "FROM a\nARG \"U=https://e/x\"\nADD $U /x\n",
        // A quoted `<<EOF` opens no heredoc, so the next line is an instruction.
        "FROM a\nRUN echo \"a <<EOF b\"\nADD https://e/x /x\nEOF\n",
        "\u{feff}FROM a\nADD https://e/x /x\n",
    ];
    for text in cases {
        let err = add_error(text).unwrap_or_else(|| panic!("must refuse: {text}"));
        assert!(err.contains("remote source"), "{text}: {err}");
        assert!(err.contains("RUN curl"), "{err}");
    }
}

#[test]
fn an_add_source_the_build_cant_know_is_refused() {
    for text in [
        "FROM a\nADD $URL /x\n",
        "FROM a\nARG URL\nADD ${URL} /x\n",
        "FROM a\nADD ${U#x} /x\n",
        "FROM a\nADD \"https://e/x /x\n",
    ] {
        let err = add_error(text).unwrap_or_else(|| panic!("must refuse: {text}"));
        assert!(err.contains("can't be checked"), "{text}: {err}");
    }
}

#[test]
fn local_and_heredoc_add_is_allowed() {
    for text in [
        "FROM a\nADD app.tar.gz /opt/\n",
        "FROM a\nADD --chown=1:1 src/ dst/\n",
        "FROM a\nADD [\"a b\", \"c\", \"/d/\"]\n",
        "FROM a\nARG F=local.tgz\nADD $F /x\n",
        "FROM a\nADD \\$literal /x\n",
        "FROM a\nADD <<EOF /etc/conf\nhttps://not-a-source\nEOF\n",
        "FROM a\nCOPY https://looks-remote /x\n",
        "FROM a\nRUN curl https://e/x -o /x\n",
    ] {
        assert_eq!(add_error(text), None, "{text}");
    }
}

#[test]
fn remote_sources_are_urls_and_git_remotes() {
    for s in [
        "https://a/b",
        "http://a",
        "git://h/r",
        "git+ssh://h/r",
        "s3://b/k",
        "git@h:r.git",
    ] {
        assert!(is_remote(s), "{s}");
    }
    for s in ["a/b", "./x://y", "://x", "file.tar", "C:\\x", "dir/git@x"] {
        assert!(!is_remote(s), "{s}");
    }
}

#[test]
fn an_arg_or_env_name_the_build_cant_know_is_refused() {
    for text in [
        "FROM a\nARG $N=https://e/x\nADD local /x\n",
        "FROM a\nENV $N=https://e/x\nADD local /x\n",
        "FROM a\nENV NOVALUE\nADD local /x\n",
        "FROM a\nENV A=1 B\nADD local /x\n",
    ] {
        assert!(add_error(text).is_some(), "must refuse: {text}");
    }
}

fn sources(args: &str) -> Vec<String> {
    let parsed = parse(&format!("ADD {args}")).unwrap();
    add_sources(&parsed.instructions[0]).unwrap()
}

#[test]
fn add_sources_drop_the_destination_and_heredocs() {
    assert_eq!(sources("--chown=1 a b /d/"), ["a", "b"]);
    assert_eq!(sources("[\"x y\", \"/d\"]"), ["x y"]);
    assert_eq!(sources("<<EOF /etc/f\nbody\nEOF"), Vec::<String>::new());
    // Quotes don't group words: buildah splits at whitespace, then removes them per word.
    assert_eq!(sources("\"q u\" /d"), ["\"q", "u\""]);
    assert_eq!(sources("htt\"ps\"://e/x /d"), ["htt\"ps\"://e/x"]);
}
