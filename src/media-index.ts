import fs from 'node:fs'
import { readdir } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog'
import {
  getAttributeRevision,
  hasBurnedMetadata,
  hasBurnedOverlay,
  pruneTags,
} from './file-attributes.ts'
import { VIDEO_MIME_TYPES } from './trim.ts'
import { describeConvertJob, outputPathFor, planFileAction, type ConvertJob } from './convert.ts'
import { getTrimStateRevision, readTrimState, type TrimState } from './trim-state.ts'
import { getDurationRevision, getVideoDurationSeconds } from './duration.ts'

const log = new Logger({ name: 'media-index' })
const WATCH_DEBOUNCE_MS = 300

const VIDEO_EXTENSIONS = new Set(Object.keys(VIDEO_MIME_TYPES))

export type IndexedFile = {
  path: string
  name: string
  relative: string
  relativeToFolder: string
  folder: string
  ext: string
  isVideo: boolean
  isTemporary: boolean
}

export type PlannedConvertJob = {
  filePath: string
  file: string
  folder: string
  action: string
}

export type FolderSummary = {
  revision: string
  folders: string[]
  counts: Record<string, number>
  concatCounts: Record<string, number>
  videoCounts: Record<string, number>
  rootCount: number
  trimFiles: Record<string, string[]>
  /** Full (untrimmed) duration in seconds per video file, keyed by folder then folder-relative file. */
  trimDurations: Record<string, Record<string, number>>
  /** Planned Convert jobs (delete/trim/convert) for all folders. */
  convertJobs: PlannedConvertJob[]
}

function isTemporary(relative: string): boolean {
  return (
    relative.includes('.in_progress.') ||
    relative.includes('.overlaid.') ||
    relative.includes('.partial.')
  )
}

function compareByPath(a: string, b: string): number {
  const nameA = path.posix.basename(a)
  const nameB = path.posix.basename(b)
  if (nameA < nameB) return -1
  if (nameA > nameB) return 1
  return a < b ? -1 : a > b ? 1 : 0
}

/**
 * In-memory index of the media directory, updated only by fs.watch events.
 * File attributes (burned overlay / metadata tags) are cached once per file
 * fingerprint and shared by convert, trim, and concat.
 */
export class MediaIndex {
  readonly dir: string
  files: Map<string, IndexedFile> = new Map()
  folders: string[] = []
  revision = 0

  private watcher: fs.FSWatcher
  private timer: NodeJS.Timeout | undefined
  private scanning = false
  private scanQueued = false
  private cachedSummary: FolderSummary | undefined
  private summaryPending: Promise<FolderSummary> | undefined
  private summaryPendingRevision = ''

  constructor(dir: string) {
    this.dir = path.resolve(dir)
    this.watcher = fs.watch(this.dir, { recursive: true }, () => this.scheduleScan())
    void this.scan()
  }

  close(): void {
    this.watcher.close()
    if (this.timer) clearTimeout(this.timer)
  }

  private scheduleScan(): void {
    if (this.timer) clearTimeout(this.timer)
    this.timer = setTimeout(() => {
      this.timer = undefined
      void this.scan()
    }, WATCH_DEBOUNCE_MS)
  }

  private async scan(): Promise<void> {
    if (this.scanning) {
      this.scanQueued = true
      return
    }

    this.scanning = true
    try {
      const { files, folders } = await this.readTree()
      this.files = files
      this.folders = folders
      pruneTags(new Set(files.keys()))
      this.revision++
    } catch (error) {
      log.error('media scan failed', { error })
    } finally {
      this.scanning = false
      if (this.scanQueued) {
        this.scanQueued = false
        void this.scan()
      }
    }
  }

  private async readTree(): Promise<{ files: Map<string, IndexedFile>; folders: string[] }> {
    const entries = await readdir(this.dir, { withFileTypes: true, recursive: true })
    const files = new Map<string, IndexedFile>()
    const folderSet = new Set<string>()

    for (const entry of entries) {
      if (entry.isDirectory()) {
        if (entry.parentPath === this.dir && !entry.name.startsWith('.')) {
          folderSet.add(entry.name)
        }
        continue
      }
      if (!entry.isFile()) continue

      const absolute = path.resolve(entry.parentPath, entry.name)
      const relative = path.relative(this.dir, absolute).split(path.sep).join('/')
      const parts = relative.split('/')
      const folder = parts.length > 1 ? parts[0] : ''
      const ext = path.extname(entry.name).toLowerCase()
      const hidden = entry.name.startsWith('.') || parts.some((part) => part.startsWith('.'))
      const temporary = hidden || isTemporary(relative)

      files.set(absolute, {
        path: absolute,
        name: entry.name,
        relative,
        relativeToFolder: folder ? parts.slice(1).join('/') : relative,
        folder,
        ext,
        isVideo: VIDEO_EXTENSIONS.has(ext),
        isTemporary: temporary,
      })
    }

    return { files, folders: Array.from(folderSet).sort() }
  }

  private entries(folder?: string): IndexedFile[] {
    const result: IndexedFile[] = []
    for (const file of this.files.values()) {
      if ((!folder || file.folder === folder) && !file.isTemporary) {
        result.push(file)
      }
    }
    return result
  }

  /** Folder holding the .trim-state.json that governs an indexed file. */
  private trimDirFor(file: IndexedFile): string {
    return file.folder ? path.join(this.dir, file.folder) : this.dir
  }

  /**
   * Convert jobs for `folder` (or all folders when omitted): files marked for
   * deletion, plus unburned .mov and trim-marked videos to convert/trim/stamp.
   */
  async convertJobsInFolder(folder?: string): Promise<ConvertJob[]> {
    return this.planConvertJobs(this.entries(folder))
  }

  /** Shared planner used by both the /process route and summary counts. */
  private async planConvertJobs(files: IndexedFile[]): Promise<ConvertJob[]> {
    const candidates = files
      .filter((f) => f.isVideo)
      .sort((a, b) => compareByPath(a.relative, b.relative))

    const trimStates = new Map<string, TrimState>()
    await Promise.all(
      Array.from(new Set(candidates.map((f) => this.trimDirFor(f)))).map(async (dir) => {
        trimStates.set(dir, await readTrimState(dir))
      }),
    )

    const planned = await Promise.all(
      candidates.map(async (f): Promise<ConvertJob | null> => {
        const targetDir = this.trimDirFor(f)
        const trimKey = f.relativeToFolder
        const entry = trimStates.get(targetDir)?.files[trimKey]
        const action = planFileAction(
          entry,
          entry?.deleted ? true : await hasBurnedOverlay(f.path),
          f.ext,
        )
        if (!action) return null

        if (action.kind === 'delete') {
          return { kind: 'delete', filePath: f.path, targetDir, trimKey }
        }

        return {
          kind: 'convert',
          filePath: f.path,
          targetDir,
          trimKey,
          trim: action.trim,
          overlay: action.overlay,
        }
      }),
    )
    const jobs = planned.filter((job): job is ConvertJob => job !== null)

    // Never clobber an input of another job in the same batch or two jobs
    // that would write to the same output path.
    const inputs = new Set(jobs.map((job) => path.resolve(job.filePath)))
    const outputs = new Set<string>()
    return jobs.filter((job) => {
      if (job.kind !== 'convert') return true
      const input = path.resolve(job.filePath)
      const output = path.resolve(outputPathFor(job.filePath))
      if (output !== input && (inputs.has(output) || outputs.has(output))) {
        log.warn('skipping job because its output path is also a queued input or output', {
          filePath: job.filePath,
          output,
        })
        return false
      }
      outputs.add(output)
      return true
    })
  }

  /** Direct-child .mp4 files with burned=1 metadata, sorted by name. */
  async concatFilesInFolder(folder?: string): Promise<string[]> {
    const candidates = this.entries(folder).filter(
      (f) => f.ext === '.mp4' && !f.relativeToFolder.includes('/'),
    )
    const result: string[] = []
    await Promise.all(
      candidates.map(async (f) => {
        if (await hasBurnedMetadata(f.path)) result.push(f.path)
      }),
    )
    return result.sort(compareByPath)
  }

  /** All video files under `folder` (recursive), sorted by name (earliest to latest). */
  videoFilesInFolder(folder?: string): string[] {
    return this.entries(folder)
      .filter((f) => f.isVideo)
      .map((f) => (folder ? f.relativeToFolder : f.relative))
      .sort(compareByPath)
  }

  /** Memoized folder counts for the shared dropdown, recomputed only when the index, cached attributes, or trim marks change. */
  async summary(): Promise<FolderSummary> {
    const revision = `${this.revision}:${getAttributeRevision()}:${getTrimStateRevision()}:${getDurationRevision()}`
    if (this.cachedSummary?.revision === revision) return this.cachedSummary
    if (!this.summaryPending || this.summaryPendingRevision !== revision) {
      this.summaryPendingRevision = revision
      this.summaryPending = this.computeSummary(revision)
        .then((summary) => {
          this.cachedSummary = summary
          return summary
        })
        .finally(() => {
          this.summaryPending = undefined
        })
    }
    return this.summaryPending
  }

  private async computeSummary(revision: string): Promise<FolderSummary> {
    const all = this.entries()
    const jobs = await this.planConvertJobs(all)

    const concatBurned = new Map<string, boolean>()
    await Promise.all(
      all
        .filter((f) => f.ext === '.mp4')
        .map(async (f) => {
          concatBurned.set(f.path, await hasBurnedMetadata(f.path))
        }),
    )

    const counts: Record<string, number> = {}
    const concatCounts: Record<string, number> = {}
    const videoCounts: Record<string, number> = {}
    const trimFiles: Record<string, string[]> = {}
    let rootCount = 0

    for (const job of jobs) {
      const parts = path.relative(this.dir, job.filePath).split(path.sep)
      const folder = parts.length > 1 ? parts[0]! : ''
      if (folder) counts[folder] = (counts[folder] ?? 0) + 1
      else rootCount++
    }

    for (const f of all) {
      if (!f.folder) continue
      if (f.ext === '.mp4' && !f.relativeToFolder.includes('/') && concatBurned.get(f.path)) {
        concatCounts[f.folder] = (concatCounts[f.folder] ?? 0) + 1
      }
      if (f.isVideo) {
        videoCounts[f.folder] = (videoCounts[f.folder] ?? 0) + 1
      }
    }

    for (const folder of this.folders) {
      trimFiles[folder] = this.videoFilesInFolder(folder)
    }

    const trimDurations: Record<string, Record<string, number>> = {}
    for (const folder of this.folders) trimDurations[folder] = {}
    await Promise.all(
      all
        .filter((f) => f.isVideo && f.folder)
        .map(async (f) => {
          const seconds = await getVideoDurationSeconds(f.path)
          if (seconds !== null) trimDurations[f.folder]![f.relativeToFolder] = seconds
        }),
    )

    const convertJobs = jobs.map((job) => {
      const parts = path.relative(this.dir, job.filePath).split(path.sep)
      return {
        filePath: job.filePath,
        file: path.basename(job.filePath),
        folder: parts.length > 1 ? parts[0]! : '',
        action: describeConvertJob(job),
      }
    })

    return {
      revision,
      folders: this.folders,
      counts,
      concatCounts,
      videoCounts,
      rootCount,
      trimFiles,
      trimDurations,
      convertJobs,
    }
  }
}
