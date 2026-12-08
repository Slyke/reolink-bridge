# Docker deployment

Build the image with Git, Cargo, jq and Podman or Docker. For a new checkout, copy [`.env.example`](../.env.example) to `.env` at the repository root. Set `BUILD_USERNAME` to your registry namespace and `BUILD_VERSION` to the release tag for the version in `Cargo.toml`. Set `BUILD_REGISTRY` for the primary registry and `MIRROR_DOMAIN` for an optional second registry. Authenticate the selected builder to each registry before publishing.

```bash
export BUILD_VERSION=v0.1.0
./build.sh --build-only
./build.sh --verify-only
./build.sh --push-only
```

Use `--version TAG` to override `BUILD_VERSION` for one command. Command-line options take precedence over the shell, then the selected env file. With automatic file selection, root `.env` overrides existing settings in `local-only/.build.env`. To select another file, use `BUILD_ENV` or pass its path. Pass `-` as the path to use shell settings alone. An optional second argument overrides the mirror for that run, including an empty string to disable it.

The example selects `BUILD_MODE=build-and-push`. Run `./build.sh` to use the configured mode. A checkout with no mode configured defaults to a local build. The script checks the package version and any existing release Git tag, then verifies the image’s revision and version before publishing its image ID. It publishes the release and commit-specific tags plus any space-separated `PUSH_TAGS`. The `latest` alias requires a stable release. After a failed push, the script attempts the remaining tags and returns the first error status. It removes temporary local mirror tags after each push attempt and lists the successfully published tags.

Set `BUILD_CI_RUN_ID` to identify a CI run in the build metadata.

The image exposes the build inputs as `APP_BUILD_HASH`, `APP_VERSION`, `APP_BUILD_DATE`, `APP_GIT_SHA`, `APP_GIT_DIRTY`, and `APP_CI_RUN_ID`. Startup logs and both health probes report the version and short build hash.

## Run with local configuration

Mount `./local-only` to supply `bridge.json5` and persist generated TLS files. The image defaults to UID and GID `10001`. The following example uses the host account so the container can read and write a directory it owns. Replace `v0.1.0-abc1234def56` with the image tag you built, and export the environment variables referenced by your config.

```bash
docker run --rm \
  --user "$(id -u):$(id -g)" \
  --mount "type=bind,source=$PWD/local-only,target=/app/local-only" \
  -p 8080:8080 \
  -e CAMERA_PASSWORD -e CAMERA_BRIDGE_WS_TOKEN \
  -e LOG_RUNTIME_ENABLED=true -e RUNTIME_NAME=camera-bridge \
  reolink-bridge:v0.1.0-abc1234def56
```

Set `http.listen` to `0.0.0.0:8080` for this port mapping. Check `/livez` and `/readyz` over HTTP or HTTPS as configured. [Runtime metadata and logging](./configuration.md#logging) · [TLS options](./tls.md)

## Recording playback temporary files

Set `api.recordings.temporaryDirectory` to the recording workspace. It defaults to `/tmp`. Set the value to `null` to disable recorded-video playback. The runtime user needs write access to the selected directory. Missing or unwritable storage disables recorded-video playback. Card statistics and file searches are exposed through their read endpoints.

For Kubernetes, mount a disk-backed `emptyDir` at the configured path and give user/group `10001` write access, for example with `fsGroup: 10001`. The temporary cache is reconstructed after pod replacement. Retain the existing certificate volume independently.

Set `api.recordings.cache.maxBytes` and `api.recordings.cache.ttlSeconds` to bound the converted-video cache by total bytes and inactivity. Defaults are 2147483648 bytes (2 GiB) and 600 seconds (10 minutes). Playback renews the idle lifetime, and size pressure evicts the least recently played clips. Oversized clips fail playback. Allow space beyond the cache budget for native downloads, conversions, and files held by active responses. A volume size limit can cap the entire workspace.

~~~json
{
  "api": {
    "recordings": {
      "temporaryDirectory": "/tmp",
      "cache": { "maxBytes": 2147483648, "ttlSeconds": 600 }
    }
  }
}
~~~
