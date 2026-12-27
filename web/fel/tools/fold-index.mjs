// SPDX-License-Identifier: LGPL-3.0-only
// usage: node fold-index.mjs <name> : media/<name>-index.json (prep-media.mjs) as the plain text index the curve fold measurement
// reads (rust/aether-dovi/examples/fel-curve-fold.rs): one "rpuOffset rpuLength" line per access unit in decode order (-1 -1 without
// an RPU), then "display " and the decode index of every frame in the order shown.
import fs from 'node:fs';
const dir = new URL('../media/', import.meta.url).pathname, name = process.argv[2];
const { aus, display } = JSON.parse(fs.readFileSync(`${dir}${name}-index.json`, 'utf8'));
const lines = aus.map(a => (a.rpu ? `${a.rpu[0]} ${a.rpu[1]}` : '-1 -1'));
lines.push('display ' + display.join(' '));
fs.writeFileSync(`${dir}${name}-index.txt`, lines.join('\n') + '\n');
console.log(`${aus.length} access units`);
