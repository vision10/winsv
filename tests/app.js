'use strict';
// The process hosted by tests/behaviour.js. It refuses to stop on Ctrl+C, starts a child that does the same
// and, with DETACH set, one more that is detached; it can restart its own service, write a lot of output, end
// by itself, and hang.
const http = require('http');
const { spawn, execFile } = require('child_process');

const stubborn = "process.on('SIGINT', () => {}); setInterval(() => {}, 1000)";
const grandchild = spawn(process.execPath, ['-e', stubborn], { stdio: 'ignore' });
let detached;
if (process.env.DETACH) {
  detached = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { detached: true, stdio: 'ignore' });
  detached.unref();
}
process.on('SIGINT', () => console.log('ignoring SIGINT'));
console.error('a line on the error output');

http.createServer((req, res) => {
  if (req.url === '/restart') { execFile(process.env.WRAPPER, ['restart!'], (error, out, err) => console.log('restart! ->', error && error.code, out, err)) }
  if (req.url === '/noise') { for (let i = 0; i < 200; i++) { console.log('line ' + i + ' ' + 'x'.repeat(40)) } }
  if (req.url === '/exit') { res.on('finish', () => process.exit(0)) }
  if (req.url === '/hang') { res.on('finish', () => { for (;;) { /* alive, and of no use to anyone */ } }) }
  res.writeHead(200, { Connection: 'close' });
  res.end(JSON.stringify({ pid: process.pid, grandchild: grandchild.pid, detached: detached && detached.pid, pre: process.env.FROM_FILE }));
}).listen(Number(process.env.PORT), '127.0.0.1', () => console.log('listening'));
