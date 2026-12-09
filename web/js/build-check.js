// Server build checks: the first WebSocket `state` after each (re)connect carries
// `build` ({version, sha, id}, see docs/api.md). The first one a page sees is the build
// it loaded with; a later one with another id means the server was updated under it.

/** Returns `changed(build)`: true when `build.id` differs from the first id it was given. */
export function buildWatcher() {
  let loaded = null;
  return (build) => {
    const id = build && typeof build.id === 'string' ? build.id : null;
    if (!id) return false; // an older server without builds
    if (loaded === null) {
      loaded = id;
      return false;
    }
    return id !== loaded;
  };
}

/** `0.1.0 (abc1234)`, or just the version from an older server without `sha`. */
export function formatVersion(info) {
  if (!info || !info.version) return '';
  return info.sha ? `${info.version} (${info.sha})` : info.version;
}
