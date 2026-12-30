import { serve } from '@hono/node-server'
import { Hono } from 'hono'
import path from 'node:path';
import { convertToMp4 } from './convert.ts';
import { readFile, stat } from 'node:fs/promises'
import { createReadStream, readFileSync } from 'node:fs'
import { Readable } from 'node:stream'
import { streamSSE } from 'hono/streaming';
import { burnOverlay } from './burn-overlay.ts';
import { concatenateFolder, DEFAULT_OUTPUT } from './concatenate.ts';
import { VIDEO_MIME_TYPES } from './trim.ts';
import { ProcessQueue } from './process-queue.ts';
import { MediaIndex } from './media-index.ts';
import { readTrimState, updateTrimFile, type TrimFileState } from './trim-state.ts';
import { getSettings, updateSettings } from './settings.ts';
import { processTrimJob, deleteVideoFile, type TrimApplyJob } from './trim-apply.ts';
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
const RESOLVED_DIR = path.resolve(DIR)

/** Resolve a folder query parameter inside MEDIA_DIR, or undefined if invalid. */
function folderPath(folder?: string): string | undefined {
  if (!folder) return RESOLVED_DIR
  const target = path.resolve(RESOLVED_DIR, folder)
  if (target !== RESOLVED_DIR && !target.startsWith(RESOLVED_DIR + path.sep)) {
    return undefined
  }
  return target
}

/** Validate an output filename so it stays inside the chosen folder. */
function outputName(value?: string): string | undefined {
  const name = value?.trim() || DEFAULT_OUTPUT
  if (
    name !== path.basename(name) ||
    name.startsWith('.') ||
    name.includes('\\') ||
    name.includes('\0')
  ) {
    return undefined
  }
  return name
}

type ConcatenationJob = { folder: string; output: string }

const processQueue = new ProcessQueue<string>(
  async (file, signal) => {
    const newFile = await convertToMp4(file, signal);
    await burnOverlay(newFile, signal);
  },
  getSettings().parallelJobs,
)
const concatenationQueue = new ProcessQueue<ConcatenationJob>(
  async (job, signal) => {
    await concatenateFolder(job.folder, signal, job.output)
  },
  1,
)
const trimApplyQueue = new ProcessQueue<TrimApplyJob>(
  async (job, signal) => {
    await processTrimJob(job, signal)
  },
  getSettings().parallelJobs,
)
const mediaIndex = new MediaIndex(DIR);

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
        data: JSON.stringify(await buildStatus()),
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
  const files = await mediaIndex.convertibleInFolder(folder)
  processQueue.add(...files)

  return c.text('ok');
})

app.post('/concatenate', async (c) => {
  const targetDir = folderPath(c.req.query('folder') || undefined)
  const output = outputName(c.req.query('output') || undefined)
  if (!targetDir || !output) {
    return c.json({ ok: false, message: 'Invalid folder or output file name' }, 400)
  }

  try {
    const files = await mediaIndex.concatFilesInFolder(c.req.query('folder') || undefined)
    if (files.length === 0) {
      return c.json({ ok: false, message: `No .mp4 files with burned metadata found in ${targetDir}` }, 400)
    }

    void concatenationQueue.add({ folder: targetDir, output }).catch((error) => {
      if (error instanceof Error && error.name === 'AbortError') return
      log.error('concatenation job failed', { folder: targetDir, output, error })
    })

    return c.json({ ok: true, clips: files.length, output })
  } catch (error) {
    log.error('failed to start concatenation', { folder: targetDir, output, error })
    return c.json(
      { ok: false, message: error instanceof Error ? error.message : String(error) },
      500,
    )
  }
})

app.get('/folders', async (c) => {
  return c.json(await mediaIndex.summary())
})

app.get('/trim-files', (c) => {
  const month = c.req.query('month') || c.req.query('folder')
  if (month && !folderPath(month)) {
    return c.json({ ok: false, message: 'Invalid month', files: [] }, 400)
  }

  return c.json({ files: mediaIndex.videoFilesInFolder(month) })
})

app.get('/trim-state', async (c) => {
  const month = c.req.query('month')
  const targetDir = month ? folderPath(month) : undefined
  if (!month || !targetDir) {
    return c.json({ ok: false, message: 'Invalid month' }, 400)
  }

  return c.json(await readTrimState(targetDir))
})

app.post('/trim-state', async (c) => {
  const month = c.req.query('month')
  const targetDir = month ? folderPath(month) : undefined
  if (!month || !targetDir) {
    return c.json({ ok: false, message: 'Invalid month' }, 400)
  }

  const body = await c.req.json<{ file?: unknown; deleted?: unknown; trimPoints?: unknown }>().catch(() => null)
  if (!body || typeof body.file !== 'string') {
    return c.json({ ok: false, message: 'Invalid request body' }, 400)
  }
  const patch: TrimFileState = {}
  if (body.deleted !== undefined) {
    if (typeof body.deleted !== 'boolean') {
      return c.json({ ok: false, message: 'Invalid deleted value' }, 400)
    }
    patch.deleted = body.deleted
  }
  if (body.trimPoints !== undefined) {
    if (
      !Array.isArray(body.trimPoints) ||
      body.trimPoints.length > 2 ||
      !body.trimPoints.every((point) => typeof point === 'number' && Number.isFinite(point) && point >= 0)
    ) {
      return c.json({ ok: false, message: 'Invalid trim points' }, 400)
    }
    patch.trimPoints = [...body.trimPoints].sort((a, b) => a - b)
  }
  if (Object.keys(patch).length === 0) {
    return c.json({ ok: false, message: 'Invalid request body' }, 400)
  }
  if (!mediaIndex.videoFilesInFolder(month).includes(body.file)) {
    return c.json({ ok: false, message: 'File not found' }, 404)
  }

  return c.json(await updateTrimFile(targetDir, body.file, patch))
})

/** Resolve a trim-state relative file path to an absolute path inside `targetDir`. */
function resolveTrimFilePath(targetDir: string, file: string): string | undefined {
  const resolved = path.join(targetDir, ...file.split('/'))
  if (!resolved.startsWith(path.resolve(targetDir) + path.sep)) return undefined
  return resolved
}

app.post('/trim-apply', async (c) => {
  const month = c.req.query('month')
  const targetDir = month ? folderPath(month) : undefined
  if (!month || !targetDir) {
    return c.json({ ok: false, message: 'Invalid month' }, 400)
  }

  const state = await readTrimState(targetDir)
  const videoFiles = new Set(mediaIndex.videoFilesInFolder(month))

  const toDelete: Array<{ file: string; filePath: string }> = []
  const toTrim: TrimApplyJob[] = []

  for (const [file, entry] of Object.entries(state.files)) {
    if (!videoFiles.has(file)) continue
    const filePath = resolveTrimFilePath(targetDir, file)
    if (!filePath) continue

    if (entry.deleted) {
      toDelete.push({ file, filePath })
    } else if (entry.trimPoints && entry.trimPoints.length === 2) {
      toTrim.push({
        targetDir,
        month,
        file,
        filePath,
        start: entry.trimPoints[0],
        end: entry.trimPoints[1],
      })
    }
  }

  if (toDelete.length === 0 && toTrim.length === 0) {
    return c.json({ ok: true, deleted: 0, queued: 0, message: 'Nothing to apply' })
  }

  // Perform deletions immediately — they're fast (just unlink).
  let deleted = 0
  const deleteErrors: string[] = []
  for (const { file, filePath } of toDelete) {
    try {
      await deleteVideoFile(filePath)
      await updateTrimFile(targetDir, file, { deleted: false })
      deleted++
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      log.error('failed to delete file', { filePath, message })
      deleteErrors.push(`${file}: ${message}`)
    }
  }

  // Queue trim jobs to run in parallel via the worker pool.
  if (toTrim.length > 0) {
    void Promise.all(
      toTrim.map((job) =>
        trimApplyQueue.add(job).catch((error) => {
          if (error instanceof Error && error.name === 'AbortError') return
          log.error('trim job failed', { file: job.file, message: error instanceof Error ? error.message : String(error) })
        }),
      ),
    )
  }

  return c.json({
    ok: true,
    deleted,
    queued: toTrim.length,
    processingFiles: [...new Set([...toDelete.map(d => d.file), ...toTrim.map(t => t.file)])],
    deleteErrors: deleteErrors.length > 0 ? deleteErrors : undefined,
  })
})

app.get('/trim-media', async (c) => {
  const month = c.req.query('month')
  const file = c.req.query('file')
  const targetDir = month ? folderPath(month) : undefined
  if (!targetDir || !file) {
    return c.text('Invalid month or file', 400)
  }

  let filePath: string
  let size: number
  try {
    const files = mediaIndex.videoFilesInFolder(month)
    if (!files.includes(file)) return c.text('Not found', 404)
    filePath = path.join(targetDir, ...file.split('/'))
    if (!filePath.startsWith(path.resolve(targetDir) + path.sep)) {
      return c.text('Not found', 404)
    }
    const info = await stat(filePath)
    if (!info.isFile()) return c.text('Not found', 404)
    size = info.size
  } catch {
    return c.text('Not found', 404)
  }

  c.header('Accept-Ranges', 'bytes')
  c.header('Content-Type', VIDEO_MIME_TYPES[path.extname(file).toLowerCase()] ?? 'application/octet-stream')

  const streamFile = (start: number, end: number) =>
    Readable.toWeb(createReadStream(filePath, { start, end })) as ReadableStream

  if (size === 0) {
    c.header('Content-Length', '0')
    return c.body(null, 200)
  }

  const invalidRange = () => {
    c.header('Content-Range', `bytes */${size}`)
    return c.body(null, 416)
  }

  const range = c.req.header('range')
  if (!range) {
    c.header('Content-Length', String(size))
    return c.body(streamFile(0, size - 1), 200)
  }

  const match = /^bytes=(\d*)-(\d*)$/.exec(range.trim())
  if (!match || (match[1] === '' && match[2] === '')) return invalidRange()

  let start: number
  let end: number
  if (match[1] === '') {
    const suffix = Number(match[2])
    if (suffix <= 0) return invalidRange()
    start = Math.max(0, size - suffix)
    end = size - 1
  } else {
    start = Number(match[1])
    end = match[2] === '' ? size - 1 : Math.min(Number(match[2]), size - 1)
  }
  if (!Number.isSafeInteger(start) || start >= size || start > end) return invalidRange()

  c.header('Content-Range', `bytes ${start}-${end}/${size}`)
  c.header('Content-Length', String(end - start + 1))
  return c.body(streamFile(start, end), 206)
})

app.post('/stop', async (c) => {
  processQueue.cancel()
  concatenationQueue.cancel()
  trimApplyQueue.cancel()
  await Promise.all([processQueue.onIdle(), concatenationQueue.onIdle(), trimApplyQueue.onIdle()])

  return c.text('ok');
})

app.get('/settings', (c) => {
  return c.json(getSettings())
})

app.post('/settings', async (c) => {
  const body = await c.req.json<Partial<Record<string, unknown>>>()
  const settings = updateSettings(body)

  processQueue.setConcurrency(settings.parallelJobs)
  trimApplyQueue.setConcurrency(settings.parallelJobs)

  return c.json(settings)
})

async function buildStatus() {
  return {
    buildCommit: BUILD_COMMIT,
    buildDate: BUILD_DATE,
    queueSize: processQueue.size,
    parallelJobs: processQueue.concurrency,
    activeWorkers: processQueue.workerCount,
    convertibleFilesCount: mediaIndex.convertibleCount(),
    folders: await mediaIndex.summary(),
    settings: getSettings(),
    activeJobs: processQueue.activeItems.map((a) => ({
      file: path.basename(a.item),
      startedAt: a.startedAt.toString(),
    })),
    memory: readMemory(),
    progress: processQueue.progress,
    concatenationQueueSize: concatenationQueue.size,
    activeConcatenations: concatenationQueue.activeItems.map((a) => ({
      folder: path.basename(a.item.folder) || a.item.folder,
      output: a.item.output,
      startedAt: a.startedAt.toString(),
    })),
    trimApplyQueueSize: trimApplyQueue.size,
    trimApplyProgress: trimApplyQueue.progress,
    activeTrimApplies: trimApplyQueue.activeItems.map((a) => ({
      file: path.basename(a.item.filePath),
      month: a.item.month,
      startedAt: a.startedAt.toString(),
    })),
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
