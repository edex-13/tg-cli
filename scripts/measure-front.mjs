// Run against an isolated copy of the Angular workspace; optionally test rebuilds.
import { spawn, execFile } from 'node:child_process';
import { readFile, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { performance } from 'node:perf_hooks';

const [workspaceArgument, label = 'front', verifyChanges] = process.argv.slice(2);
if (!workspaceArgument) throw new Error('Usage: node scripts/measure-front.mjs <isolated-workspace> <label> [verify]');
const workspace = resolve(workspaceArgument);
const port = 4321;
const started = performance.now();
let output = '';
let exited = false;
const child = spawn(process.execPath, [
  resolve(workspace, 'node_modules/@angular/cli/bin/ng.js'),
  'serve', '--host', '127.0.0.1', '--port', String(port),
], {
  cwd: workspace,
  windowsHide: true,
  env: { ...process.env, NG_CLI_ANALYTICS: 'false', NG_BUILD_DEBUG_PERF: '1', NO_COLOR: '1' },
  stdio: ['ignore', 'pipe', 'pipe'],
});
child.stdout.on('data', (chunk) => { output += chunk.toString(); });
child.stderr.on('data', (chunk) => { output += chunk.toString(); });
child.on('exit', () => { exited = true; });
child.on('error', (error) => { output += error.message; exited = true; });

async function waitFor(condition, description, timeout = 180000) {
  const deadline = performance.now() + timeout;
  while (!condition()) {
    if (exited) throw new Error(`Angular exited: ${output.slice(-5000)}`);
    if (performance.now() > deadline) throw new Error(`Timed out: ${description}\n${output.slice(-5000)}`);
    await new Promise((resolve) => setTimeout(resolve, 150));
  }
}

async function mainBundle() {
  const response = await fetch(`http://127.0.0.1:${port}/main.js?probe=${Date.now()}`);
  if (!response.ok) throw new Error(`main.js returned ${response.status}`);
  return response.text();
}

try {
  await waitFor(() => output.includes(`http://127.0.0.1:${port}/`), 'initial build');
  const initialSeconds = (performance.now() - started) / 1000;
  const initialMatch = output.match(/generation complete\. \[([\d.]+) seconds\]/);
  console.log(JSON.stringify({ label, readySeconds: initialSeconds, bundleSeconds: Number(initialMatch?.[1]) }));
  await mainBundle();

  if (verifyChanges === 'verify') {
    const mainPath = resolve(workspace, 'src/main.ts');
    const originalMain = await readFile(mainPath, 'utf8');
    try {
      for (const marker of ['TG_FRONT_PROBE_FIRST', 'TG_FRONT_PROBE_SECOND']) {
        const previousLength = output.length;
        const changeStarted = performance.now();
        await writeFile(mainPath, `${originalMain}\nconsole.info('${marker}');\n`);
        await waitFor(() => output.slice(previousLength).includes('generation complete.'), marker);
        const bundle = await mainBundle();
        if (!bundle.includes(marker)) throw new Error(`Changed TypeScript missing from served main.js: ${marker}`);
        if (marker.endsWith('SECOND') && bundle.includes('TG_FRONT_PROBE_FIRST')) throw new Error('Previous TypeScript is still served');
        console.log(JSON.stringify({ marker, rebuildSeconds: (performance.now() - changeStarted) / 1000 }));
      }
    } finally {
      await writeFile(mainPath, originalMain);
    }
  }
} finally {
  await writeFile(resolve(workspace, `${label}.log`), output);
  if (!exited) {
    await new Promise((resolve) => {
      if (process.platform === 'win32') execFile('taskkill', ['/PID', String(child.pid), '/T', '/F'], { windowsHide: true }, resolve);
      else { child.kill('SIGTERM'); resolve(); }
    });
  }
}
