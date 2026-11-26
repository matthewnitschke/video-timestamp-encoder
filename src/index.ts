import { serve } from '@hono/node-server'
import { Hono } from 'hono'
import path from 'node:path';
import { FileWatcher } from './watcher.ts';
import { convertToMp4 } from './convert.ts';
import fs, { readdir } from 'node:fs/promises'
import { streamSSE } from 'hono/streaming';
import { burnOverlayRust, hasBurnedOverlay } from './burn-overlay.ts';
import { ProcessQueue } from './process-queue.ts';


const DIR = process.env.MEDIA_DIR
if (!DIR) throw Error('Missing MEDIA_DIR env var')

const processQueue = new ProcessQueue<string>(
  async (file) => {
    await convertToMp4(file);
    await burnOverlayRust(file);
  }
)

const app = new Hono()

app.get('/', (c) => {
  return c.text(
    [
      `Queue size: ${processQueue.size}`,
      processQueue.processing 
        ? `Processing: ${formatTime(processQueue.currentRuntime)} `
        : `Processing: none`
    ].join('\n')
  )
})

app.post('/process', async (c) => {
  const entries = await readdir(
    path.resolve(DIR), 
    { withFileTypes: true, recursive: true },
  );

  for (let entry of entries) {
    if (!entry.isFile()) continue;

    const file = path.resolve(DIR, path.join(entry.parentPath, entry.name));

    // dont add in-progress conversions to the queue
    if (
      file.includes('.in_progress.') || 
      file.includes('.overlaid.') || 
      file.includes('.partial.')
    ) continue;

    if (await hasBurnedOverlay(file)) continue;

    processQueue.add(file);
  }

  return c.redirect('/');
})

function formatTime(duration: Temporal.Duration | undefined) {
  if (!duration) return '';

  let hour = Math.abs(duration.hours);
  let min = Math.abs(duration.minutes);
  let sec = Math.abs(duration.seconds);

  return `(${hour}hr ${min}min ${sec}sec)`
}

serve({
  fetch: app.fetch,
  port: 3000
}, (info) => {
  console.log(`Server is running on http://localhost:${info.port}`)
})
