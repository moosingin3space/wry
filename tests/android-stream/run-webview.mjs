// Copyright 2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

// Run against an adb-forwarded WebView DevTools HTTP endpoint, using Node 22+.
import fs from 'node:fs';

const endpoint = process.argv[2] ?? 'http://127.0.0.1:9223';
const pages = await (await fetch(new URL('/json', endpoint))).json();
const page = pages.find(page => page.title === 'WRY streaming custom protocol');
if (!page) throw new Error('Streaming example WebView not found');
const socket = new WebSocket(page.webSocketDebuggerUrl);
const timeout = setTimeout(() => {
  socket.close();
  console.error('WebView checks timed out');
  process.exit(1);
}, 30000);
try {
  await new Promise((resolve, reject) => {
    socket.onopen = resolve;
    socket.onerror = reject;
  });
  const response = new Promise(resolve => {
    socket.onmessage = event => {
      const message = JSON.parse(event.data);
      if (message.id === 1) resolve(message);
    };
  });
  socket.send(JSON.stringify({id: 1, method: 'Runtime.evaluate', params: {
    expression: fs.readFileSync(new URL('./webview.js', import.meta.url), 'utf8'),
    awaitPromise: true,
    returnByValue: true,
  }}));
  const message = await response;
  const result = message.result?.result?.value;
  if (message.error || message.result?.exceptionDetails || !result?.pass) {
    throw new Error(JSON.stringify(message));
  }
  console.log(JSON.stringify(result, null, 2));
} finally {
  clearTimeout(timeout);
  socket.close();
}
