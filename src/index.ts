import { serve } from '@hono/node-server'
import { Hono } from 'hono'
import path from 'node:path';
import { convertToMp4 } from './convert.ts';
import { readFile, readdir } from 'node:fs/promises'
import { streamSSE } from 'hono/streaming';
import { burnOverlayRust, hasBurnedOverlay } from './burn-overlay.ts';
import { ProcessQueue } from './process-queue.ts';
import { ConvertibleFilesMonitor } from './convertable-files-monitor.ts';
import { concatenateYear, findOverlaidYears } from './concatenate.ts';
import { getSettings, updateSettings } from './settings.ts';


const DIR = process.env.MEDIA_DIR
if (!DIR) throw Error('Missing MEDIA_DIR env var')

const processQueue = new ProcessQueue<string>(
  async (file, signal) => {
    let newFile = await convertToMp4(file, signal);
    await burnOverlayRust(newFile, signal);
  },
  getSettings().parallelJobs,
)
const concatenationQueue = new ProcessQueue<string>(
  (year) => concatenateYear(DIR, year),
)
const convertibleFilesMonitor = new ConvertibleFilesMonitor(DIR);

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
  processQueue.add(...convertibleFilesMonitor.files)

  return c.text('ok');
})

app.post('/stop', async (c) => {
  processQueue.cancel()
  await processQueue.onIdle()

  return c.text('ok');
})

app.post('/concatenate', async (c) => {
  concatenationQueue.add(...await findOverlaidYears(DIR))

  return c.text('ok');
})

app.get('/settings', (c) => {
  return c.json(getSettings())
})

app.post('/settings', async (c) => {
  const body = await c.req.json<Partial<Record<string, unknown>>>()
  const settings = updateSettings(body)

  processQueue.setConcurrency(settings.parallelJobs)

  return c.json(settings)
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
    parallelJobs: processQueue.concurrency,
    activeWorkers: processQueue.workerCount,
    concatenating: concatenationQueue.processing,
    concatenationYear: concatenationQueue.currentItem,
    concatenationRuntime: formatTime(concatenationQueue.currentRuntime) || undefined,
    convertibleFilesCount: convertibleFilesMonitor.files.size,
    settings: getSettings(),
  }
}

serve({
  fetch: app.fetch,
  port: Number(process.env.PORT ?? 3000)
}, (info) => {
  console.log(`Server is running on http://localhost:${info.port}`)
})
