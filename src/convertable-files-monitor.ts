import fs from "fs";
import { readdir } from "fs/promises";
import path from 'path';
import { hasBurnedOverlay } from "./burn-overlay.ts";

export class ConvertibleFilesMonitor {
  files: Set<string> = new Set()

  private dir: string

  constructor(dir: string) {
    this.dir = dir
    fs.watch(this.dir, {recursive: true}, () => {
      this.analyze()
    })
    this.analyze();
  }

  private async analyze() {
    this.files = await this.getConvertibleFiles()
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
