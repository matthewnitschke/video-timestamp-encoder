import fs from "fs";
import { readdir } from "fs/promises";
import path from 'path';
import { hasBurnedOverlay } from "./burn-overlay.ts";

const ANALYZE_DEBOUNCE_MS = 1500

export class ConvertibleFilesMonitor {
  files: Set<string> = new Set()
  folders: string[] = []

  readonly dir: string
  private analyzeTimer: NodeJS.Timeout | undefined
  private analyzing = false
  private analyzeQueued = false

  constructor(dir: string) {
    this.dir = dir
    fs.watch(this.dir, { recursive: true }, () => this.scheduleAnalyze())
    void this.analyze()
  }

  /**
   * Returns the set of convertible files inside the given subfolder
   * (relative to the monitored media dir). An empty/undefined folder
   * returns all files.
   */
  filesInFolder(folder?: string): Set<string> {
    if (!folder) return this.files
    const prefix = path.resolve(this.dir, folder) + path.sep
    const result = new Set<string>()
    for (const file of this.files) {
      if (file.startsWith(prefix) || file === path.resolve(this.dir, folder)) {
        result.add(file)
      }
    }
    return result
  }

  private scheduleAnalyze(): void {
    if (this.analyzeTimer) clearTimeout(this.analyzeTimer)
    this.analyzeTimer = setTimeout(() => {
      this.analyzeTimer = undefined
      void this.analyze()
    }, ANALYZE_DEBOUNCE_MS)
  }

  private async analyze(): Promise<void> {
    if (this.analyzing) {
      this.analyzeQueued = true
      return
    }

    this.analyzing = true
    try {
      const { files, folders } = await this.scan()
      this.files = files
      this.folders = folders
    } finally {
      this.analyzing = false
      if (this.analyzeQueued) {
        this.analyzeQueued = false
        void this.analyze()
      }
    }
  }

  private async scan(): Promise<{ files: Set<string>; folders: string[] }> {
    const resolvedDir = path.resolve(this.dir)
    const entries = await readdir(
      resolvedDir,
      { withFileTypes: true, recursive: true },
    );

    const files: Set<string> = new Set();
    const folderSet: Set<string> = new Set();

    for (let entry of entries) {
      const relative = path.join(entry.parentPath, entry.name);
      const absolute = path.resolve(this.dir, relative);

      if (entry.isDirectory()) {
        // Track direct subfolders of the media dir (skip hidden folders starting with .)
        if (entry.parentPath === resolvedDir && !entry.name.startsWith('.')) {
          folderSet.add(entry.name);
        }
        continue;
      }

      if (!entry.isFile()) continue;

      // dont add in-progress conversions to the queue
      if (
        absolute.includes('.in_progress.') ||
        absolute.includes('.overlaid.') ||
        absolute.includes('.partial.')
      ) continue;

      if (await hasBurnedOverlay(absolute)) continue;

      files.add(absolute);
    }

    return { files, folders: Array.from(folderSet).sort() };
  }

}
