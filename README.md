# kontestis-evaluator-rs

### Redis TLS

```sh
REDIS_URL=rediss://user:password@redis.example:6379/0
REDIS_CA_FILE=/etc/redis-ca/ca.crt
REDIS_REQUIRE_TLS=true
```

### Testcases as links

`input` and `output` of a testcase are either the content itself (a JSON string) or a link to it:

```json
{
  "url": "https://storage.example/testcases/a.in?X-Amz-Signature=...",
  "cache_key": "testcases/a.in",
  "sha256": "optional, checked after downloading"
}
```

Files are downloaded before the program starts and kept on disk. They are identified by
`cache_key`, not by `url`, so the same key must never be used for different content. If a file
can't be downloaded, the testcase ends with `system_error`. Links have to stay valid for as long as
the evaluation can take, including the time it waits in the queue.

```sh
# must be writable, and must not be visible inside isolate (it holds expected outputs)
TESTCASE_CACHE_DIR=/var/cache/kontestis-evaluator/testcases
# least recently used files are removed above this size
# should fit the testcases of everything being judged at the same time with room to spare,
# otherwise files are removed before they are used and have to be downloaded again
TESTCASE_CACHE_MAX_SIZE_MB=2048
```

### Docker
A built release binary is needed for the docker build to work
```sh
cargo build --release
docker build -t kontestis-evaluator-v2 .
```

```sh
docker run --privileged --env RUN_WITH_CGROUPS=true --env RUN_WITH_QUOTAS=false --add-host=host.docker.internal:host-gateway --env REDIS_URL=redis://host.docker.internal:6379 kontestis-evaluator-v2:latest
```
