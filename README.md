# goodshed

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

The registry: it keeps the code of functions, WebAssembly and container images alike, and hands it out by its
digest. It follows the
[OCI distribution specification](https://github.com/opencontainers/distribution-spec/blob/main/spec.md), which
`docker push` uses.

> **Status: early.** `docker push` and `docker pull` work, images can be deleted, and unused files are cleaned
> up. [stationmaster](https://github.com/marshalyard/stationmaster) decides who may do what, and
> each tenant has a limit on its space. [roundhouse](https://github.com/marshalyard/roundhouse) fetches functions from
> it. The [design](https://marshalyard.github.io/docs/design/goodshed.html)
> says what comes next.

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

- **Without stationmaster,** a password in `server.password` lets its holder do everything. Clients send it as HTTP
  Basic, with any user name, so `docker login` works. Without either, goodshed only starts if it listens on
  its own machine.
- **Put a proxy with TLS in front** if it is reached over a network. The password or the token can be read on the way
  otherwise, and Docker refuses to use plain HTTP except on `localhost`. [Below](#reaching-it-from-other-machines)
  is one that works.
- A change of the config needs a restart. `SIGTERM` lets what is being sent finish, for up to 25 seconds.

## Who may do what

With a `stationmaster` section in the config, policies decide. [How to connect a
component](https://github.com/marshalyard/stationmaster#connecting-a-component) is said there; goodshed prints its
name and public key when it starts. Then sign in with a token of your account:

```sh
stationmaster token --for goodshed | docker login localhost:8070 -u token --password-stdin
```

It is valid for an hour. Then sign in again and repeat the push: files that arrived are not sent twice.

| Action | Allows |
|---|---|
| `goodshed:PullImage` | reading images, files and tags |
| `goodshed:PushImage` | uploading files, storing images, and setting or moving a tag |
| `goodshed:DeleteImage` | deleting images, tags and files |

```yaml
kind: Policy
name: push-resize
tenant: shop
statements:
  - effect: allow
    actions: ["goodshed:PullImage", "goodshed:PushImage"]
    resources: ["goodshed:shop:repository/resize"]
```

- **`docker push` needs both of the first two,** as it looks first at what is there.
- **Whoever may push decides what a function does** once that code is deployed.
- **A function may pull the code of its own tenant** without a policy, unless one denies it. So keep secrets out of
  code.
- **Every request is checked,** so removing an account or its policy ends its access at once, whatever its token says.
  A download or an upload that has begun is finished.
- **A refusal does not say whether there is such a repository.**
- Other tools send the token in `Authorization: Bearer` or `Marshalyard-Token`.
- While stationmaster is down, goodshed decides with its copy of the policies. Until it has one, it answers `503`.

## What it answers

| Address | Gives |
|---|---|
| `GET /v2/` | `200`, if the caller is known |
| `GET /v2/<name>/manifests/<tag or digest>` | an image: the document that lists its files |
| `GET /v2/<name>/blobs/<digest>` | a file, or a part of it with `Range` |
| `GET /v2/<name>/tags/list` | the tags, up to 1,000 at once; `n` and `last` ask for others |
| `GET /v2/<name>/referrers/<digest>` | the images about this one, such as signatures; `artifactType` chooses a kind |
| `POST /v2/<name>/blobs/uploads/` | the address of a new upload, which takes `PATCH`, `PUT`, `GET` and `DELETE` |
| `PUT /v2/<name>/manifests/<tag or digest>` | stores an image |
| `DELETE /v2/<name>/manifests/<tag or digest>` | deletes only the tag, or the image with all its tags |
| `DELETE /v2/<name>/blobs/<digest>` | takes a file from the repository, unless an image there needs it |

`HEAD` works for images and files too. Other methods get `405`, and other addresses `404`, in the
[words of the standard](https://github.com/opencontainers/distribution-spec/blob/main/spec.md#error-codes).

- **A `201` means that it is on disk,** and still there after a power cut.
- **An upload that broke off can go on,** also after a restart of goodshed. `GET` on its address says where.
- **An image is refused** if a file that it lists is not in the same repository, or if it is larger than 4 MiB
  without its files.
- **A file can be taken over** from another repository of the same tenant without uploading it again.

A name is `shop/resize`: the tenant, and what it is called there. `resize` alone belongs to the tenant `default`.
Names with more parts are refused.

## Deleting

Docker has no command for this, so send the request yourself:

```sh
curl -X DELETE http://localhost:8070/v2/shop/alpine/manifests/v1            # only the tag
curl -X DELETE http://localhost:8070/v2/shop/alpine/manifests/sha256:4b1d…  # the image and its tags
```

- **An image without a tag stays,** because a function may still run it by its digest.
- **An image or a file that another image needs** is refused with `405`. Delete that image first.
- **The space comes back later.** A file is deleted when no image of the tenant has used it for 24 hours, and nobody
  uploaded it or asked whether it is there. `storage.keep_unused` changes that time. It is there for pushes, which
  send the files before the image that uses them.
- **goodshed does not know what is deployed.** Look before you delete what a function may still run.
- An image type that names its files in fields other than `config`, `layers`, `blobs` and `manifests` can be stored, but
  goodshed does not know that it uses them, and cleans them up.

**A deleted tenant** loses all of it. When stationmaster says that a tenant was deleted, goodshed refuses every
request for it with `404`, waits for those that are still running, and removes its folder: images, files and uploads.

## Limits

| Setting | Default | More gets |
|---|---|---|
| `limits.tenant` | 5 GiB for all that one tenant keeps, with unfinished uploads | `403` |
| `limits.file` | 2 GiB for one file | `413` |
| `limits.uploads` | 16 requests of one tenant that send something at once | `429`, and to try again after a second |
| `limits.keep_free` | 1 GiB of the disk stays free, for all tenants together | `503` |

- **A file counts once** for a tenant, however many images and repositories use it, and in whole blocks of 4 KiB.
- **Space is counted while bytes arrive.** An upload that goes over a limit is over, and its space is free at once.
- **What you delete makes space later,** after `storage.keep_unused`, as [described above](#deleting). A tenant that has no
  space left can still pull and delete.
- **A lower limit deletes nothing.** The tenant cannot push until it has less.
- **Pushes stop while some of the disk is still free,** and get `503`, as a full disk would also stop the deleting that
  makes space. Pulling, deleting and cleaning go on. An upload that was stopped can go on later.
- All tenants together may be allowed more than the disk holds, so watch `goodshed_free_bytes`.

## Reaching it from other machines

[`examples/Caddyfile`](examples/Caddyfile) puts [Caddy](https://caddyserver.com) in front, on the same machine. Let
goodshed listen on `127.0.0.1:8070`, and choose a name that leads to this machine:

```sh
GOODSHED_ADDRESS=goodshed.example caddy run --config examples/Caddyfile
```

- **A name that the internet knows** gets a certificate by itself, if port 80 or 443 can be reached from there. Nothing
  has to be done on other machines.
- **A name inside your network,** ending in `.internal` or `.local`, gets one that Caddy makes. Each machine that uses
  goodshed has to trust it. Copy `caddy/pki/authorities/local/root.crt` from Caddy's
  [data folder](https://caddyserver.com/docs/conventions#data-directory) to
  `/etc/docker/certs.d/goodshed.internal/ca.crt` there. With another port than 443, the folder is called
  `goodshed.internal:8443`.
- **Only `/v2/` can be reached.** `/metrics` and the other addresses stay on this machine.
- **With another proxy,** allow large requests, pass them on as they arrive, and close idle connections to goodshed
  after less than 10 seconds. Many proxies refuse more than a few MiB unless told otherwise.

## Backup

Copying the folder is enough while goodshed is stopped. While it runs, use
[`examples/backup.sh`](examples/backup.sh), which needs `sqlite3`:

```sh
examples/backup.sh /var/lib/goodshed /backup/2026-12-28
```

- **Do not simply copy a running goodshed.** SQLite's database consists of
  [several files](https://www.sqlite.org/howtocorrupt.html#_backup_or_restore_while_a_transaction_is_active) that change
  together, so the copy could be broken or miss the last pushes. The script asks SQLite for a copy of each tenant's
  database, and copies the files after it.
- **It must take less than `storage.keep_unused`,** 24 hours by default. After that, a
  file that the copied database needs could be cleaned up before it is copied. If a file goes away while it is copied, the script
  stops; run it again.
- **It has the images whose push was answered** before it began, and perhaps some that came during it.
  Unfinished uploads are left out.
- **Keep it secret.** It has the code of all tenants, and `identity.key`, which is goodshed's private key.

To restore, stop goodshed, put the copy in place of `storage.path`, owned by the user that goodshed runs as,
and start it. Pushes since the backup are gone; pushing again gives the same digests. Images and tags deleted since are back. Never run the old one and
the restored one at the same time with stationmaster, as both have the same key.

## Operating it

- Everything is in `storage.path`: a folder for each tenant, with its files and a SQLite database. With
  stationmaster, `identity.key` is there too, which is secret, and the copy of the policies. Only one
  goodshed can use it at a time.
- `GET /healthz` and `/readyz` answer `200`. `/metrics` is in the Prometheus format. They answer everyone, so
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
| `goodshed_deletes_total` | images deleted, by `tenant` |
| `goodshed_cleaned_bytes_total` | bytes of unused files deleted, by `tenant` |
| `goodshed_used_bytes` | space that counts for the limit, by `tenant` |
| `goodshed_free_bytes` | bytes that are free on the disk |
| `goodshed_access_checks_total` | requests that were checked, by `result`: `allowed`, `denied`, or `unknown` callers |
| `goodshed_stationmaster_connected` | whether stationmaster can be reached: 1 or 0 |
| `goodshed_policies_age_seconds` | for how long the copy of the policies may have been out of date |
| `goodshed_policies_refused` | changes from stationmaster that could not be used |
| `goodshed_spans_total` | spans that were sent or dropped, if tracing is on |

- Every push and deletion is written to the log, with who did it if stationmaster is asked, and so is what is cleaned up. That happens once an hour, while goodshed
  runs.
- At most 128 connections are served at once. A client that sends nothing, or takes nothing of what is sent, for
  30 seconds is disconnected.

## Logs

With `logbook:` set, what goodshed says on standard error goes to [logbook](https://github.com/marshalyard/logbook) too.
A push or a delete is a line about its repository, `goodshed:<tenant>:repository/<name>`, so those whom a policy lets
can read who did it.

```yaml
logbook: { url: http://logbook:8030 }
```

With stationmaster, goodshed signs the lines as itself.

## Tests

```sh
cargo test
cargo test --test docker -- --ignored       # needs Docker
CADDY=/usr/bin/caddy cargo test --test proxy -- --ignored --skip docker  # needs Caddy
```

The standard's own tests are a Go program. [How to run them](tests/conformance.rs) is said there; CI does it for
every change.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
