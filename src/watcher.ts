import fs from 'node:fs';
import { access, constants, readdir } from 'node:fs/promises';
import path from 'node:path';
import { Logger } from 'tslog';

const log = new Logger({ name: 'watcher' })

export class FileWatcher {
  queue = new Set<string>();
  processing: {
    fileName: string,
    startTime: Date
  } | undefined;


  errors: Error[] = []

  private onProcess: (path: string) => Promise<void>;
  private onError: (e: Error) => void;
  private dir: string;

  constructor(dir: string, onProcess: (path: string) => Promise<void>, onError: (e: Error) => void) {
    this.dir = dir;
    this.onProcess = onProcess;
    this.onError = onError;

    fs.watch(
      dir, 
      { recursive: true }, 
      (eventType, filename) => {
        if (!filename) return;
        if (filename.includes('in_progress')) return;
        
        const abs = path.resolve(dir, filename);
        this.queue.add(abs);
      } 
    ).on('error', this.handleError);

    this.cycle();
  }

  async reProcess() {
    const entries = await readdir(this.dir, { withFileTypes: true, recursive: true });

    entries
      .filter((ent) => ent.isFile())
      .map((ent) => path.resolve(this.dir, ent.name))
      .forEach((ent) => this.queue.add(ent))
  }

  private cycle() {
    setTimeout(async () => {
      await this.process();
      this.cycle()
    }, 250)
  }

  private async process() {
    const filePath = this.queue.values().next().value
    if (!filePath) return;
    this.queue.delete(filePath);
    this.processing = {
      fileName: path.basename(filePath),
      startTime: new Date()
    }

    // if the file is moved outside of the path, it reports the _old_
    // location. Only process for files in the dir
    if (!await this.checkPathExists(filePath)) return;
    
    try {
      await this.onProcess(filePath)
    } catch(e) {
      this.handleError(e);
    } finally {
      this.processing = undefined;
    }
  }

  private handleError(error: unknown) {
    if (Error.isError(error)) {
      this.errors.push(error)
    } else if (typeof error === 'string') {
      this.errors.push(new Error(error))
    } else {
      this.errors.push(new Error(`Unknown Error: ${error}`))
    }

    this.onError(this.errors[this.errors.length - 1]);
  }

  private async checkPathExists(path: string) {
    try {
      await access(path, constants.F_OK);
      return true;
    } catch {
      return false;
    }
  }
}
