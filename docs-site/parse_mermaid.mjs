// Read `[{page, chart}]` from standard input and fail on a chart that Mermaid does not parse.
import { text } from 'node:stream/consumers';
import { JSDOM } from 'jsdom';

// Mermaid's parsers expect a browser's `window`, which must exist before it is imported.
const { window } = new JSDOM('');
Object.assign(globalThis, { window, document: window.document });
const { default: mermaid } = await import('mermaid');

for (const { page, chart } of JSON.parse(await text(process.stdin))) {
  try {
    await mermaid.parse(chart);
  } catch (error) {
    console.error(`${page}: mermaid block does not parse: ${error.message}`);
    process.exitCode = 1;
  }
}
