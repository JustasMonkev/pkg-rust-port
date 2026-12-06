'use strict';

const fs = require('fs');
const path = require('path');
const dep = require('dev-files-dep');
const assetsDep = require('dev-files-assets-dep');

const base = path.join(__dirname, 'node_modules', 'dev-files-dep');
const files = [
  'package.json',
  'LICENSE',
  'lib/data.txt',
  'test/shared.js',
  'index.d.ts',
  'lib/index.js.map',
  'README.md',
  'CHANGELOG.md',
  'src/index.ts',
  'test/check.js',
  'docs/index.html',
];

console.log(dep.answer(), assetsDep.typesLength());
console.log(files.map((file) => `${file}=${fs.existsSync(path.join(base, file))}`).join(' '));
console.log(`notes.md=${fs.existsSync(path.join(__dirname, 'notes.md'))}`);
console.log(fs.readFileSync(path.join(base, 'lib/data.txt'), 'utf8').trim());
