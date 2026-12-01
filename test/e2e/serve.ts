/**
 * Run the stand-in server as a process, for tests outside Bun (the Rust
 * crates, the WASM binding). Initial notes come as JSON in argv[2]; prints
 * the URL on the first line of stdout and runs until stdin closes.
 */
import { startTestServer } from './server.ts';

const initial = process.argv[2] ? JSON.parse(process.argv[2]) : {};
const server = await startTestServer(initial);
process.stdout.write(`${server.url}\n`);
process.stdin.resume();
process.stdin.on('end', async () => {
  await server.close();
  process.exit(0);
});
