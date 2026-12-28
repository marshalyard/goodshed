# goodshed

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

The registry: it keeps the code of functions, WebAssembly and container images alike, and hands it out by its
digest. It follows the
[OCI distribution specification](https://github.com/opencontainers/distribution-spec/blob/main/spec.md), which
`docker push` uses.

> **Status: early.** `docker push` and `docker pull` work, with one password for everyone. Nothing can be
> deleted yet, there are no limits on space, and roundhouse does not fetch functions from it yet. So use it only
> on your own machine. The [design](https://marshalyard.github.io/docs/design/goodshed.html) says what comes next.

## Run it

You need Rust 1.95 or newer.

```sh
cargo build --release
./target/release/goodshed run goodshed.example.yaml
```

```sh
curl -i http://localhost:8070/v2/
```

Push an image to it, and pull it again:

```sh
docker tag alpine localhost:8070/shop/alpine:v1
docker push localhost:8070/shop/alpine:v1
docker pull localhost:8070/shop/alpine:v1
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
| `GET /v2/<name>/referrers/<digest>` | the images about this one, such as signatures; `artifactType` chooses a kind |
| `POST /v2/<name>/blobs/uploads/` | the address of a new upload, which takes `PATCH`, `PUT`, `GET` and `DELETE` |
| `PUT /v2/<name>/manifests/<tag or digest>` | stores an image |

`HEAD` works for images and files too. Other methods get `405`, and other addresses `404`, in the
[words of the standard](https://github.com/opencontainers/distribution-spec/blob/main/spec.md#error-codes).

- **A `201` means that it is on disk,** and still there after a power cut.
- **An upload that broke off can go on,** also after a restart of goodshed. `GET` on its address says where.
- **An image is refused** if a file that it lists is not in the same repository, or if it is larger than 4 MiB
  without its files.
- **A file can be taken over** from another repository of the same tenant without uploading it again.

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
| `goodshed_pushes_total` | images stored, by `tenant` |
| `goodshed_received_bytes_total` | bytes received, by `tenant` |
| `goodshed_spans_total` | spans that were sent or dropped, if tracing is on |

- Every push is written to the log.
- At most 128 connections are served at once. A client that sends nothing, or takes nothing of what is sent, for
  30 seconds is disconnected.

**Known limit:** uploads that nobody goes on with stay in `uploads/` in the folder of their tenant. They can be
deleted while goodshed is stopped.

## Tests

```sh
cargo test
cargo test --test docker -- --ignored       # needs Docker
```

The standard's own tests are a Go program. [How to run them](tests/conformance.rs) is said there; CI does it for
every change.

## Next

1. Delete, and clean up files that nothing uses.
2. Tenants, with stationmaster's policies and limits.
3. roundhouse fetches functions from here.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
