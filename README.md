# goodshed

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

The registry: it keeps the code of functions, WebAssembly and container images alike, and hands it out by its
digest. It follows the
[OCI distribution specification](https://github.com/opencontainers/distribution-spec/blob/main/spec.md), which
`docker push` uses.

> **Status: just started.** It can hand out images, and nothing can be pushed to it yet, so there is no use for
> it so far. The [design](https://marshalyard.github.io/docs/design/goodshed.html) says what comes next.

## Run it

You need Rust 1.95 or newer.

```sh
cargo build --release
./target/release/goodshed run goodshed.example.yaml
```

```sh
curl -i http://localhost:8070/v2/
```

`goodshed check <config.yaml>` only checks a config. Every setting is in
[the example](goodshed.example.yaml).

- **A password** in `server.password` lets its holder do everything. Clients send it as HTTP Basic, with any user
  name, so `docker login` works. Without a password, goodshed only starts if it listens on its own machine.
- **Put a proxy with TLS in front** if it is reached over a network. The password can be read on the way
  otherwise, and Docker refuses to use plain HTTP except on `localhost`.
- A change of the config needs a restart. `SIGTERM` lets what is being sent finish, for up to 25 seconds.

## What it answers

| Address | Gives |
|---|---|
| `GET /v2/` | `200`, if the password is right |
| `GET /v2/<name>/manifests/<tag or digest>` | an image: the document that lists its files |
| `GET /v2/<name>/blobs/<digest>` | a file, or a part of it with `Range` |
| `GET /v2/<name>/tags/list` | the tags, up to 1,000 at once; `n` and `last` ask for others |

`HEAD` works for images and files too. All else is refused with `405` or `404`, in the
[words of the standard](https://github.com/opencontainers/distribution-spec/blob/main/spec.md#error-codes).

A name is `shop/resize`: the tenant, and what it is called there. `resize` alone belongs to the tenant `default`.
Names with more parts are refused.

## Operating it

- Everything is in `storage.path`: a folder for each tenant, with its files and a SQLite database. Only one
  goodshed can use it at a time.
- `GET /healthz` and `/readyz` answer `200`. `/metrics` is in the Prometheus format. These need no password, so
  limit who can reach them.
- A file that is missing on disk or has the wrong size is answered with `500`, and the log says which. Clients
  compare the digest themselves.

| Metric | Counts |
|---|---|
| `goodshed_requests_total` | requests, by `status` |
| `goodshed_pulls_total` | images given out, by `tenant` |
| `goodshed_sent_bytes_total` | bytes sent, by `tenant` |
| `goodshed_spans_total` | spans that were sent or dropped, if tracing is on |

**Known limit:** at most 128 connections are served at once, and a client that stops reading in the middle of a
file keeps its connection.

## Tests

```sh
cargo test
cargo test --test docker -- --ignored       # needs Docker
```

The standard's own tests are a Go program. [How to run them](tests/conformance.rs) is said there; CI does it for
every change.

## Next

1. Push: `docker push` works, and what is pushed can be pulled.
2. Delete, and clean up files that nothing uses.
3. Tenants, with stationmaster's policies and limits.
4. roundhouse fetches functions from here.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
