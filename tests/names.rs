//! Names and digests become part of a path, so what is not one has to be refused.

use goodshed::name::{Algorithm, Digest, Reference, Repository, Tag};

#[test]
fn a_repository_has_one_or_two_parts() {
    let parts = |text: &str| {
        let repository: Repository = text.parse().unwrap();
        (
            repository.tenant().to_string(),
            repository.name().to_string(),
        )
    };
    assert_eq!(parts("shop/resize"), ("shop".into(), "resize".into()));
    assert_eq!(parts("resize"), ("default".into(), "resize".into()));
    assert_eq!(parts("default/resize"), parts("resize"));
    let longest = format!("{}/{}", "t".repeat(63), "n".repeat(128));
    for good in ["a/b", "a--b/c", "0/a.b_c__d---e", "tags/list", &longest] {
        assert_eq!(good.parse::<Repository>().unwrap().to_string(), good);
    }
    for bad in [
        "", "/", "/a", "a/", "a//b", "a/b/c", ".", "..", "../a", "a/..", "a/.b", "a/b.", "a/b..c",
        "a/b___c", "a/b._c", "a/b-_c", "A/b", "a/B", "a_b/c", "a.b/c", "-a/b", "a-/b", "a/b c",
        "a/b%2e", "a/é", "a\\b", "a/b\n", "a/b\0",
    ] {
        assert!(bad.parse::<Repository>().is_err(), "{bad:?}");
    }
    let why = "a/b/c".parse::<Repository>().unwrap_err();
    assert!(why.contains("one or two parts"), "{why}");
    assert!(format!("a/{}", "n".repeat(129))
        .parse::<Repository>()
        .is_err());
    assert!(format!("{}/n", "t".repeat(64))
        .parse::<Repository>()
        .is_err());
}

#[test]
fn a_tag_is_plain() {
    for good in ["v2", "_", "1.0-rc.1_B", &"a".repeat(128)] {
        assert_eq!(good.parse::<Tag>().unwrap().as_str(), good);
    }
    for bad in [
        "",
        ".",
        "..",
        "-a",
        "a/b",
        "a b",
        "a+b",
        "é",
        &"a".repeat(129),
    ] {
        assert!(bad.parse::<Tag>().is_err(), "{bad:?}");
    }
}

#[test]
fn a_digest_is_the_hash_of_the_content() {
    // Published for "abc", in FIPS 180-2.
    let sha256 = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let sha512 = "sha512:ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
                  2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f";
    assert_eq!(Digest::of(Algorithm::Sha256, b"abc").to_string(), sha256);
    assert_eq!(Digest::of(Algorithm::Sha512, b"abc").to_string(), sha512);
    for good in [sha256, sha512] {
        assert_eq!(good.parse::<Digest>().unwrap().to_string(), good);
        let digest = Reference::Digest(good.parse().unwrap());
        assert_eq!(good.parse::<Reference>().unwrap(), digest);
    }
    let hex = &sha256[7..];
    for bad in [
        hex.to_string(),
        "sha256:".into(),
        format!("sha512:{hex}"),
        format!("md5:{hex}"),
        sha256.to_uppercase().replace("SHA", "sha"),
        format!("{sha256}0"),
        sha256[..70].into(),
        format!("sha256:../{}", &hex[3..]),
        format!("sha256:{}é", &hex[2..]),
    ] {
        assert!(bad.parse::<Digest>().is_err(), "{bad}");
    }
}
