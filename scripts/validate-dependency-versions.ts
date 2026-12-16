// Check the native selection only. The resolver still owns the dependency graph.
const selected = await Bun.stdin.json();
for (const { app, range, version } of selected) {
  if (!Bun.semver.satisfies(version, range)) {
    throw new Error(`The registry selected ${app} ${version}, outside the candidate range ${range}`);
  }
}
