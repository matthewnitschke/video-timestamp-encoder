import fs from "fs";
import { readdir } from "fs/promises";
import path from 'path';
import { hasBurnedOverlay } from "./burn-overlay.ts";

const ANALYZE_DEBOUNCE_MS = 1500

export class ConvertibleFilesMonitor {
  files: Set<string> = new Set()

  private dir: string
  private analyzeTimer: NodeJS.Timeout | undefined
  private analyzing = false
  private analyzeQueued = false

  constructor(dir: string) {
    this.dir = dir
    fs.watch(this.dir, { recursive: true }, () => this.scheduleAnalyze())
    void this.analyze()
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
      this.files = await this.getConvertibleFiles()
    } finally {
      this.analyzing = false
      if (this.analyzeQueued) {
        this.analyzeQueued = false
        void this.analyze()
      }
    }
  }

  private async getConvertibleFiles(): Promise<Set<string>> {
    const entries = await readdir(
      path.resolve(this.dir), 
      { withFileTypes: true, recursive: true },
    );

    let files: Set<string> = new Set();

    for (let entry of entries) {
      if (!entry.isFile()) continue;

      const file = path.resolve(this.dir, path.join(entry.parentPath, entry.name));

      // dont add in-progress conversions to the queue
      if (
        file.includes('.in_progress.') || 
        file.includes('.overlaid.') || 
        file.includes('.partial.')
      ) continue;

      if (await hasBurnedOverlay(file)) continue;

      files.add(file);
    }

    return files;
  }

}
