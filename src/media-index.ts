import fs from 'node:fs'
import { readdir } from 'node:fs/promises'
import path from 'node:path'
import { Logger } from 'tslog'
import {
  cachedBurnedOverlay,
  getAttributeRevision,
  hasBurnedMetadata,
  hasBurnedOverlay,
  pruneTags,
} from './file-attributes.ts'
import { VIDEO_MIME_TYPES } from './trim.ts'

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

export type FolderSummary = {
  revision: string
  folders: string[]
  counts: Record<string, number>
  concatCounts: Record<string, number>
  videoCounts: Record<string, number>
  rootCount: number
  trimFiles: Record<string, string[]>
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

  /** Convertible .mov files under `folder` (recursive), or all when omitted. */
  async convertibleInFolder(folder?: string): Promise<Set<string>> {
    const candidates = this.entries(folder).filter((f) => f.ext === '.mov')
    const result = new Set<string>()
    await Promise.all(
      candidates.map(async (f) => {
        if (!(await hasBurnedOverlay(f.path))) result.add(f.path)
      }),
    )
    return result
  }

  /** Cached-only count of convertible .mov files for status reporting. */
  convertibleCount(): number {
    let count = 0
    for (const f of this.files.values()) {
      if (f.isTemporary || f.ext !== '.mov') continue
      if (!cachedBurnedOverlay(f.path)) count++
    }
    return count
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

  /** Memoized folder counts for the shared dropdown, recomputed only when the index or cached attributes change. */
  async summary(): Promise<FolderSummary> {
    const revision = `${this.revision}:${getAttributeRevision()}`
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
    const burned = new Map<string, boolean>()
    await Promise.all(
      all
        .filter((f) => f.ext === '.mov' || f.ext === '.mp4')
        .map(async (f) => {
          burned.set(
            f.path,
            f.ext === '.mp4'
              ? await hasBurnedMetadata(f.path)
              : await hasBurnedOverlay(f.path),
          )
        }),
    )

    const counts: Record<string, number> = {}
    const concatCounts: Record<string, number> = {}
    const videoCounts: Record<string, number> = {}
    const trimFiles: Record<string, string[]> = {}
    let rootCount = 0

    for (const f of all) {
      if (f.folder) {
        if (f.ext === '.mov' && !burned.get(f.path)) {
          counts[f.folder] = (counts[f.folder] ?? 0) + 1
        }
        if (f.ext === '.mp4' && !f.relativeToFolder.includes('/') && burned.get(f.path)) {
          concatCounts[f.folder] = (concatCounts[f.folder] ?? 0) + 1
        }
        if (f.isVideo) {
          videoCounts[f.folder] = (videoCounts[f.folder] ?? 0) + 1
        }
      } else if (f.ext === '.mov' && !burned.get(f.path)) {
        rootCount++
      }
    }

    for (const folder of this.folders) {
      trimFiles[folder] = this.videoFilesInFolder(folder)
    }

    return {
      revision,
      folders: this.folders,
      counts,
      concatCounts,
      videoCounts,
      rootCount,
      trimFiles,
    }
  }
}
