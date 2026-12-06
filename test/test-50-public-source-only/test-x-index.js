'use strict';

// Entry point of a private (unlicensed) project: always shipped as bytecode.
const pubdep = require('pubdep');
const filesdep = require('filesdep');

function privateHelper(value) {
  return value * 2;
}

console.log(JSON.stringify(pubdep.report()));
console.log(JSON.stringify(filesdep.report()));
console.log(privateHelper(21));
