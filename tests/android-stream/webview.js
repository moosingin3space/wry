// Copyright 2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

(async () => {
  const eventSource = new Promise((resolve, reject) => {
    const started = performance.now();
    const events = [];
    const source = new EventSource('/events');
    source.onmessage = event => {
      events.push({id: event.lastEventId, data: event.data, at: performance.now() - started});
      if (events.length === 10) {
        source.close();
        const pass = events.every((event, index) =>
          event.id === String(index + 1) && event.data === String(index + 1)) &&
          events[0].at < 2000 && events[9].at - events[0].at > 7000;
        resolve({pass, events});
      }
    };
    source.onerror = () => {
      source.close();
      reject(new Error('EventSource failed'));
    };
  });
  const schedules = [[], [1], [1,0,1], [2048,2048,1],
    [2047,1,2048,2049,4096,4097,1], [1,65537,1],
    [8192,8193,16384,16385,65536,65537]];
  const results = await Promise.all(schedules.map(async sizes => {
    const start = performance.now();
    const response = await fetch('/binary?' + sizes.join(','), {signal: AbortSignal.timeout(15000)});
    const reader = response.body.getReader();
    let received=0, first, reads=0;
    for (;;) {
      const {value,done} = await reader.read();
      if (done) break;
      first ??= performance.now()-start;
      reads++;
      for (const byte of value) {
        const expected = (received * 73 + 19) & 255;
        if (byte !== expected) throw new Error(`corrupt byte ${received}: ${byte} != ${expected}`);
        received++;
      }
    }
    const eof = performance.now()-start;
    const expected = sizes.reduce((a,b)=>a+b,0);
    if (received !== expected) throw new Error(`truncated ${sizes}: ${received} != ${expected}`);
    if (expected && !(first < 2000 && eof-first > 100)) throw new Error(`buffered ${sizes}: ${first},${eof}`);
    return {sizes,pass:true,received,reads,first,eof};
  }));
  const sse = await eventSource;
  return {pass:results.every(r=>r.pass) && sse.pass,results,sse};
})()
