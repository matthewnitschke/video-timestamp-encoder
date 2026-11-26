import { serve } from '@hono/node-server'
import { Hono } from 'hono'
import path from 'node:path';
import { convertToMp4 } from './convert.ts';
import { readFile, readdir } from 'node:fs/promises'
import { streamSSE } from 'hono/streaming';
import { burnOverlayRust, hasBurnedOverlay } from './burn-overlay.ts';
import { ProcessQueue } from './process-queue.ts';


const DIR = process.env.MEDIA_DIR
if (!DIR) throw Error('Missing MEDIA_DIR env var')

const processQueue = new ProcessQueue<string>(
  async (file) => {
    let newFile = await convertToMp4(file);
    await burnOverlayRust(newFile);
  }
)

const app = new Hono()

const statusPage = await readFile(new URL('./index.html', import.meta.url), 'utf8')

app.get('/', (c) => {
  // EventSource asks for text/event-stream; a normal browser visit gets the page.
  if (!c.req.header('accept')?.includes('text/event-stream')) {
    return c.html(statusPage)
  }

  c.header('Cache-Control', 'no-cache, no-transform')

  return streamSSE(c, async (stream) => {
    const publish = async () => {
      await stream.writeSSE({
        event: 'status',
        data: JSON.stringify(buildStatus()),
      })
    }

    await publish()

    while (!c.req.raw.signal.aborted) {
      await stream.sleep(500)
      if (c.req.raw.signal.aborted) break
      await publish()
    }
  })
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

  return c.text('ok');
})

function formatTime(duration: Temporal.Duration | undefined) {
  if (!duration) return '';

  let hour = Math.abs(duration.hours);
  let min = Math.abs(duration.minutes);
  let sec = Math.abs(duration.seconds);

  return `(${hour}hr ${min}min ${sec}sec)`
}

function buildStatus() {
  const currentItem = processQueue.currentItem

  return {
    queueSize: processQueue.size,
    processingItem: processQueue.processing,
    currentItem: currentItem ? path.basename(currentItem) : undefined,
    runtime: formatTime(processQueue.currentRuntime) || undefined,
  }
}

serve({
  fetch: app.fetch,
  port: 3000
}, (info) => {
  console.log(`Server is running on http://localhost:${info.port}`)
})
