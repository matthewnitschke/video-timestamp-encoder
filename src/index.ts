import { serve } from '@hono/node-server'
import { Hono } from 'hono'
import path from 'node:path';
import { convertToMp4 } from './convert.ts';
import { readFile, readdir } from 'node:fs/promises'
import { readFileSync } from 'node:fs'
import { streamSSE } from 'hono/streaming';
import { burnOverlay } from './burn-overlay.ts';
import { ProcessQueue } from './process-queue.ts';
import { ConvertibleFilesMonitor } from './convertable-files-monitor.ts';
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
    const newFile = await convertToMp4(file, signal);
    await burnOverlay(newFile, signal);
  },
  getSettings().parallelJobs,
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
  const folder = c.req.query('folder') || undefined
  const files = convertibleFilesMonitor.filesInFolder(folder)
  processQueue.add(...files)

  return c.text('ok');
})

app.get('/folders', (c) => {
  const allFiles = convertibleFilesMonitor.files
  const folderCounts = new Map<string, number>()
  let rootCount = 0

  for (const file of allFiles) {
    const relative = path.relative(convertibleFilesMonitor.dir, file)
    const parts = relative.split(path.sep)
    if (parts.length === 1) {
      rootCount++
    } else {
      const folder = parts[0]
      folderCounts.set(folder, (folderCounts.get(folder) ?? 0) + 1)
    }
  }

  return c.json({
    folders: convertibleFilesMonitor.folders,
    counts: Object.fromEntries(folderCounts),
    rootCount,
  })
})

app.post('/stop', async (c) => {
  processQueue.cancel()
  await processQueue.onIdle()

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

function buildStatus() {
  return {
    buildCommit: BUILD_COMMIT,
    buildDate: BUILD_DATE,
    queueSize: processQueue.size,
    parallelJobs: processQueue.concurrency,
    activeWorkers: processQueue.workerCount,
    convertibleFilesCount: convertibleFilesMonitor.files.size,
    settings: getSettings(),
    activeJobs: processQueue.activeItems.map((a) => ({
      file: path.basename(a.item),
      startedAt: a.startedAt.toString(),
    })),
    memory: readMemory(),
  }
}

/** Read container RSS and system memory from /proc (Linux). Returns null on
 * other platforms so the UI can hide the row cleanly. */
function readMemory(): { rssMb: number; totalMb: number; usedMb: number } | null {
  try {
    const status = readFileSync('/proc/self/status', 'utf8')
    const rssMatch = status.match(/^VmRSS:\s+(\d+)/m)
    const rssKb = rssMatch ? Number(rssMatch[1]) : 0
    const rssMb = Math.round(rssKb / 1024 * 10) / 10

    const meminfo = readFileSync('/proc/meminfo', 'utf8')
    const totalMatch = meminfo.match(/^MemTotal:\s+(\d+)/m)
    const availMatch = meminfo.match(/^MemAvailable:\s+(\d+)/m)
    const totalKb = totalMatch ? Number(totalMatch[1]) : 0
    const availKb = availMatch ? Number(availMatch[1]) : totalKb
    const usedKb = Math.max(0, totalKb - availKb)

    return {
      rssMb,
      totalMb: Math.round(totalKb / 1024),
      usedMb: Math.round(usedKb / 1024),
    }
  } catch {
    return null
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
