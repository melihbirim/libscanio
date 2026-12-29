'use strict';

// Builds the addon and puts it where index.js looks for it. CARGO_BUILD_TARGET
// selects another target, as for any Cargo build; ADDON_ARCH then names it.

const { execFileSync } = require('child_process');
const fs = require('fs');
const path = require('path');

const root = path.join(__dirname, '..');
execFileSync('cargo', ['build', '--release', '--locked', '-p', 'scanio-node'], { cwd: root, stdio: 'inherit' });

const library = { win32: 'scanio_node.dll', darwin: 'libscanio_node.dylib' }[process.platform] || 'libscanio_node.so';
const targetDir = path.resolve(root, process.env.CARGO_TARGET_DIR || 'target');
const built = path.join(targetDir, process.env.CARGO_BUILD_TARGET || '', 'release', library);
const addon = path.join(__dirname, 'binaries', `${process.platform}-${process.env.ADDON_ARCH || process.arch}.node`);
fs.mkdirSync(path.dirname(addon), { recursive: true });
// Not over the old file: a process that has it loaded would crash.
fs.rmSync(addon, { force: true });
fs.copyFileSync(built, addon);
