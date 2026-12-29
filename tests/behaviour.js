'use strict';
// What winsv does beyond the contract test of win-sv (node-win-sv/tests/acceptance/wrapper.js), on a real service.
//
//   cargo build --release
//   node tests/behaviour.js        asks for administrator rights once and prints the report
//
// The helpers of the win-sv repository are used: it is expected next to this one, or where WIN_SV_REPO says.
const { test, before, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const http = require('http');
const path = require('path');
const { execFile, execFileSync, spawnSync } = require('child_process');

const repo = path.resolve(process.env.WIN_SV_REPO || path.join(__dirname, '..', '..', 'node-win-sv'));
const win = require(repo);
const { sleep, waitFor, exec, server, tmpDir, removeDir } = require(path.join(repo, 'tests', 'acceptance', 'helpers'));
// WINSV_EXE names another build, the 32 bit one for example
const wrapper = path.resolve(process.env.WINSV_EXE || path.join(__dirname, '..', 'target', 'release', 'winsv.exe'));

const system = name => path.join(process.env.SystemRoot, 'System32', name);
const elevated = /S-1-16-(12288|16384)\b/.test(execFileSync(system('whoami.exe'), ['/groups', '/fo', 'csv', '/nh'], { encoding: 'utf8' }));
if (!process.env.NODE_TEST_CONTEXT && elevated) {
  // the elevated process: run this file as a test
  process.exitCode = spawnSync(process.execPath, ['--test', '--test-reporter=spec', __filename], { stdio: 'inherit', windowsHide: true }).status;
  return;
}
if (!elevated) {
  win.cmd.elevate(process.execPath, [__filename], { encoding: 'utf8' }).then(
    out => console.log(out),
    error => { console.log(error.stdout || error.message); process.exitCode = 1 }
  );
  return;
}

const ID = 'winsv-behaviour';
const PORT = 39420;
const dir = tmpDir();
const exe = path.join(dir, ID + '.exe');
const wrap = (...args) => exec(exe, args, { cwd: dir });
const status = async () => (await wrap('status')).stdout;
const alive = pid => { try { process.kill(pid, 0); return true } catch (e) { return false } };
const get = url => new Promise(resolve => http.get(`http://127.0.0.1:${PORT}${url}`, res => { res.resume(); res.on('end', resolve) }));
const hook = (name, text) => `<${name}><executable>cmd.exe</executable><arguments>/c echo ${text}</arguments><stdoutPath>${path.join(dir, 'hook.txt')}</stdoutPath></${name}>`;

// The number of failure actions registered for the service, read from the registry: no text to translate.
const failureActions = () => {
  const res = spawnSync(system('reg.exe'), ['query', 'HKLM\\SYSTEM\\CurrentControlSet\\Services\\' + ID, '/v', 'FailureActions'], { encoding: 'utf8' });
  const hex = (/REG_BINARY\s+([0-9A-F]+)/i.exec(res.stdout || '') || [])[1];
  // SERVICE_FAILURE_ACTIONS: the count is the fourth 32 bit number
  return hex ? Buffer.from(hex, 'hex').readUInt32LE(12) : 0;
};

const configure = (settings, onfailure = '<onfailure action="restart" delay="1 sec"/>') => fs.writeFileSync(path.join(dir, ID + '.xml'), '\ufeff' + `<service>
  <id>${ID}</id>
  <executable>${process.execPath}</executable>
  <arguments>
    "${path.join(__dirname, 'app.js')}"
    --an-argument-on-its-own-line
  </arguments>
  <env name="PORT" value="${PORT}"/>
  <env name="WRAPPER" value="%BASE%\\%SERVICE_ID%.exe"/>
  <env name="FROM_FILE" value="in %BASE%"/>
  <startmode>manual</startmode>
  <stoptimeout>3 sec</stoptimeout>
  ${onfailure}
  ${settings}
</service>`);

before(() => {
  fs.copyFileSync(wrapper, exe);
  configure(`<logpath>logs</logpath>
  <log mode="roll-by-size"><sizeThreshold>4</sizeThreshold><keepFiles>2</keepFiles></log>
  ${hook('prestart', 'prestart ran')}
  ${hook('poststop', 'poststop ran for %SERVICE_PID%')}`);
});

after(async () => {
  await wrap('uninstall');
  removeDir(dir);
});

let first;
test('install and start: environment references, a relative <logpath>, arguments on several lines, prestart', async () => {
  assert.equal((await wrap('install')).code, 0);
  const res = await wrap('start');
  assert.equal(res.code, 0, res.stdout + res.stderr);
  first = await server(PORT);
  assert.equal(first.pre.toLowerCase(), 'in ' + dir.toLowerCase());
  assert.match(fs.readFileSync(path.join(dir, 'hook.txt'), 'utf8'), /prestart ran/);
  assert.ok(fs.existsSync(path.join(dir, 'logs', ID + '.wrapper.log')), 'the logs are next to the configuration file');
  assert.ok(fs.existsSync(path.join(dir, 'logs', ID + '.out.log')));
});

test('the output log is rolled by size, keeping 2 old files', async () => {
  for (let i = 0; i < 4; i++) { await get('/noise') }
  // looked at until it settles: a roll renames the files one after the other
  const logs = () => fs.readdirSync(path.join(dir, 'logs')).filter(name => name.endsWith('.out.log')).sort();
  let last = '';
  await waitFor('rolled logs', () => {
    let now;
    try { now = logs().map(name => name + ':' + fs.statSync(path.join(dir, 'logs', name)).size).join() } catch (e) { return false }
    const settled = now === last && logs().length === 3;
    last = now;
    return settled;
  }, 10000);
  assert.deepEqual(logs(), [ID + '.0.out.log', ID + '.1.out.log', ID + '.out.log']);
  assert.ok(fs.statSync(path.join(dir, 'logs', ID + '.0.out.log')).size > 4096);
});

let second;
test('restart! called by the hosted process restarts the service', async () => {
  await get('/restart');
  second = await server(PORT, first.pid);
  assert.equal(await status(), 'Active (running)');
  await waitFor('the first process tree to be gone', () => !alive(first.pid) && !alive(first.grandchild), 10000);
});

let third;
test('killing the wrapper takes the process tree with it, and Windows restarts the service', async () => {
  const info = await win.services.get(ID);
  assert.equal((await exec(system('taskkill.exe'), ['/PID', String(info.pid), '/F'])).code, 0);
  await waitFor('the process tree to be gone', () => !alive(second.pid) && !alive(second.grandchild), 5000);
  third = await server(PORT, second.pid);
});

test('a process that ignores Ctrl+C is killed after <stoptimeout>, with what it started; poststop knows its id', async () => {
  const started = Date.now();
  const res = await wrap('stop');
  const took = Date.now() - started;
  assert.equal(res.code, 0, res.stdout + res.stderr);
  assert.ok(took >= 2500 && took < 8000, `stop took ${took} ms`);
  assert.equal(await status(), 'Inactive (stopped)');
  assert.equal(alive(third.pid), false, 'the process');
  assert.equal(alive(third.grandchild), false, 'its child');
  assert.ok(fs.readFileSync(path.join(dir, 'hook.txt'), 'utf8').includes('poststop ran for ' + third.pid));
});

test('uninstall --no-stop leaves a running service running: it is removed when it stops', async () => {
  assert.equal((await wrap('start')).code, 0);
  const res = await wrap('uninstall', '--no-stop');
  assert.equal(res.code, 0, res.stdout + res.stderr);
  assert.equal(await status(), 'Active (running)');
  assert.equal((await wrap('stop')).code, 0);
  await waitFor('the service to be removed', async () => await status() === 'NonExistent', 5000);
});

let fourth;
test('install --start; one log file with the date on each line; no wrapper log', async () => {
  configure(`<logpath>%BASE%\\combined</logpath>
  <log mode="append"><combine>true</combine><timestamp>true</timestamp><wrapper>false</wrapper></log>
  <env name="DETACH" value="1"/>
  <keepDetached>true</keepDetached>`);
  const res = await wrap('install', '--start');
  assert.equal(res.code, 0, res.stdout + res.stderr);
  assert.equal(await status(), 'Active (running)');
  fourth = await server(PORT);

  const log = path.join(dir, 'combined', ID + '.out.log');
  await waitFor('the log', () => fs.readFileSync(log, 'utf8').includes('listening'), 10000);
  const lines = fs.readFileSync(log, 'utf8').trim().split(/\r?\n/);
  assert.ok(lines.every(line => /^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d{3} /.test(line)), lines.join('\n'));
  assert.ok(lines.some(line => line.endsWith('a line on the error output')));
  assert.deepEqual(fs.readdirSync(path.join(dir, 'combined')), [ID + '.out.log']);
});

test('uninstall stops the service first; with <keepDetached> a detached process is left alone', async () => {
  assert.ok(alive(fourth.detached) && alive(fourth.grandchild));
  try {
    const res = await wrap('uninstall');
    assert.equal(res.code, 0, res.stdout + res.stderr);
    assert.equal(await status(), 'NonExistent');
    assert.equal(alive(fourth.pid), false, 'the process');
    assert.equal(alive(fourth.grandchild), false, 'its attached child');
    assert.equal(alive(fourth.detached), true, 'its detached child');
  } finally {
    try { process.kill(fourth.detached) } catch (e) { /* already gone */ }
  }
});

test('refresh removes the failure actions taken out of the file', async () => {
  configure('');
  assert.equal((await wrap('install')).code, 0);
  assert.equal(failureActions(), 1);
  configure('', '');
  const res = await wrap('refresh');
  assert.equal(res.code, 0, res.stdout + res.stderr);
  assert.equal(failureActions(), 0);
});

test('a service that is still starting can be stopped', async () => {
  configure('<prestart><executable>ping.exe</executable><arguments>-n 4 127.0.0.1</arguments></prestart>', '');
  assert.equal((await wrap('start', '--no-wait')).code, 0);
  assert.equal(await status(), 'Active (starting)');
  const res = await wrap('stop');
  assert.equal(res.code, 0, res.stdout + res.stderr);
  assert.equal(await status(), 'Inactive (stopped)');
});

test('poststop also runs when the process ends by itself, and what it started is stopped', async () => {
  configure(hook('poststop', 'poststop ran for %SERVICE_PID%'), '');
  assert.equal((await wrap('start')).code, 0);
  const fifth = await server(PORT);
  await get('/exit');
  await waitFor('the service to stop', async () => await status() === 'Inactive (stopped)', 10000);
  assert.ok(fs.readFileSync(path.join(dir, 'hook.txt'), 'utf8').includes('poststop ran for ' + fifth.pid));
  assert.equal(alive(fifth.grandchild), false, 'its child');
  assert.equal((await wrap('uninstall')).code, 0);
});

// a probe every second; two failures in a row are a failure of the service
const healthCheck = probe => `<healthcheck>${probe}<interval>1 sec</interval><timeout>1 sec</timeout><failures>2</failures><startdelay>1 sec</startdelay></healthcheck>`;
const wrapperLog = () => fs.readFileSync(path.join(dir, ID + '.wrapper.log'), 'utf8');

test('a process that no longer answers its health check is stopped, and Windows restarts the service', async () => {
  configure(healthCheck(`<url>http://127.0.0.1:${PORT}/health</url>`) + hook('poststop', 'poststop ran for %SERVICE_PID%'));
  const res = await wrap('install', '--start');
  assert.equal(res.code, 0, res.stdout + res.stderr);
  const healthy = await server(PORT);
  const before = wrapperLog().length;
  await sleep(4000);
  assert.equal((await server(PORT)).pid, healthy.pid, 'a process that answers is left alone');
  assert.doesNotMatch(wrapperLog().slice(before), /Health check/);

  await get('/hang');
  const next = await server(PORT, healthy.pid);
  assert.match(wrapperLog().slice(before), /Health check failed \(2 of 2\): no answer in time/);
  assert.equal(alive(healthy.pid), false, 'the process');
  assert.equal(alive(healthy.grandchild), false, 'its child');
  assert.ok(fs.readFileSync(path.join(dir, 'hook.txt'), 'utf8').includes('poststop ran for ' + healthy.pid));
  assert.equal(await status(), 'Active (running)');
  assert.ok(next.pid);
});

test('a health check can be a command; without <onfailure> the service stays stopped; a stop is not a failure', async () => {
  const flag = path.join(dir, 'unhealthy');
  configure(healthCheck(`<executable>cmd.exe</executable><arguments>/c if exist "${flag}" exit 1</arguments>`), '');
  assert.equal((await wrap('restart')).code, 0);
  assert.equal(failureActions(), 0);
  const healthy = await server(PORT);
  const before = wrapperLog().length;
  await sleep(4000);
  assert.equal(await status(), 'Active (running)');
  assert.equal((await wrap('stop')).code, 0);
  assert.doesNotMatch(wrapperLog().slice(before), /Health check/);

  assert.equal((await wrap('start')).code, 0);
  const second = await server(PORT, healthy.pid);
  fs.writeFileSync(flag, '');
  await waitFor('the service to stop', async () => await status() === 'Inactive (stopped)', 20000);
  assert.match(wrapperLog().slice(before), /Health check failed \(2 of 2\): cmd\.exe exited with code 1/);
  assert.equal(alive(second.pid), false, 'the process');
  assert.equal((await wrap('uninstall')).code, 0);
});

test('install --password-stdin fails when nothing can be read', async () => {
  const res = await new Promise(resolve => {
    const child = execFile(exe, ['install', '--username', '.\\nobody', '--password-stdin'], { cwd: dir, windowsHide: true },
      (error, stdout, stderr) => resolve({ code: error ? error.code : 0, stderr }));
    child.stdin.end();
  });
  assert.notEqual(res.code, 0);
  assert.match(res.stderr, /standard input/);
  assert.equal(await status(), 'NonExistent');
});

test('the virtual account of the service needs no password and no lookup', async () => {
  configure(`<serviceaccount><username>NT SERVICE\\${ID}</username></serviceaccount>`);
  const res = await wrap('install');
  assert.equal(res.code, 0, res.stdout + res.stderr);
  assert.equal((await win.services.get(ID)).account.toLowerCase(), ('NT SERVICE\\' + ID).toLowerCase());
});
