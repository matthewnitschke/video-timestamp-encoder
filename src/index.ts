import { serve } from '@hono/node-server'
import { Hono } from 'hono'
import path from 'node:path';
import { convertToMp4 } from './convert.ts';
import { readFile, readdir } from 'node:fs/promises'
import { readFileSync } from 'node:fs'
import { streamSSE } from 'hono/streaming';
import { burnOverlayRust, hasBurnedOverlay } from './burn-overlay.ts';
import { ProcessQueue } from './process-queue.ts';
import { ConvertibleFilesMonitor } from './convertable-files-monitor.ts';
import { concatenateYear, findOverlaidYears } from './concatenate.ts';
import { getSettings, updateSettings } from './settings.ts';
import { Logger } from 'tslog';

const log = new Logger({ name: 'server' });

type BuildInfo = { commit?: string; date?: string }

/** Provenance written by the Docker build; absent when running from source. */
function readBuildInfo(): BuildInfo {
  try {
    const parsed = JSON.parse(
      readFileSync(new URL('../build-info.json', import.meta.url), 'utf8'),
    ) as BuildInfo
    return parsed && typeof parsed === 'object' ? parsed : {}
  } catch {
    return {}
  }
}

const BUILD_INFO = readBuildInfo()
const BUILD_COMMIT = process.env.BUILD_COMMIT ?? BUILD_INFO.commit ?? 'unknown'
const BUILD_DATE = process.env.BUILD_DATE ?? BUILD_INFO.date ?? 'unknown'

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
  async (year) => {
    try {
      await concatenateYear(DIR, year)
    } catch (error) {
      log.error('concatenation job failed', { year, error })
      throw error
    }
  },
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
  try {
    const years = await findOverlaidYears(DIR)
    log.info('enqueue concatenation', { years, queueSize: concatenationQueue.size, processing: concatenationQueue.processing })

    if (years.length === 0) {
      log.warn('no overlaid years found to concatenate', { dir: DIR })
      return c.json({ ok: false, message: 'No overlaid years found to concatenate', years: [] }, 400)
    }

    void concatenationQueue.add(...years).catch((error) => {
      // Individual job failures are also logged by the queue worker.
      log.error('concatenation queue reported failure', { error })
    })

    return c.json({ ok: true, years });
  } catch (error) {
    log.error('failed to enqueue concatenation', { error, dir: DIR })
    return c.json({ ok: false, message: error instanceof Error ? error.message : String(error) }, 500)
  }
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
    buildCommit: BUILD_COMMIT,
    buildDate: BUILD_DATE,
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
  log.info('server started', {
    url: `http://localhost:${info.port}`,
    buildCommit: BUILD_COMMIT,
    buildDate: BUILD_DATE,
    mediaDir: DIR,
  })
})
