#!/bin/bash
# Check that versions are in sync across Cargo.toml, MCP server info, and npm packages

set -e

CARGO_VERSION=$(grep '^version = ' Cargo.toml | head -1 | sed 's/version = "\(.*\)"/\1/')
MCP_VERSION=$(grep -o 'version: "[^"]*"' src/mcp/server.rs | head -1 | sed 's/version: "\(.*\)"/\1/')
NPM_VERSION=$(node -p "require('./npm/package.json').version")
NPM_BIN_VERSION=$(node -p "require('./npm/bce-tool/package.json').version")

echo "Cargo.toml version:          $CARGO_VERSION"
echo "src/mcp/server.rs version:   $MCP_VERSION"
echo "npm/package.json version:    $NPM_VERSION"
echo "npm/bce-tool/package.json:   $NPM_BIN_VERSION"

mismatch=0
if [ "$CARGO_VERSION" != "$MCP_VERSION" ] || [ "$CARGO_VERSION" != "$NPM_VERSION" ] || [ "$CARGO_VERSION" != "$NPM_BIN_VERSION" ]; then
    mismatch=1
fi

for pkg in npm/platforms/*/package.json; do
    plat_ver=$(node -p "require('./$pkg').version")
    echo "$pkg: $plat_ver"
    if [ "$CARGO_VERSION" != "$plat_ver" ]; then
        mismatch=1
    fi
done

opt_mismatch=$(node -e "
  const pkg = require('./npm/bce-tool/package.json');
  const expected = process.argv[1];
  const bad = Object.entries(pkg.optionalDependencies || {}).filter(([, v]) => v !== expected);
  if (bad.length) {
    console.error('optionalDependencies mismatch:', bad);
    process.exit(1);
  }
" "$CARGO_VERSION" 2>&1 || true)

if [ -n "$opt_mismatch" ]; then
    echo "$opt_mismatch"
    mismatch=1
fi

if [ "$mismatch" -ne 0 ]; then
    echo "Error: Version mismatch!"
    exit 1
fi

echo "✓ All versions match: $CARGO_VERSION"
