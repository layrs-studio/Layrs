/** The part of the browser storage that drafts use, with the number of writes. */
export class MemoryStorage {
  items = new Map();
  writes = 0;
  get length() { return this.items.size; }
  key(index) { return [...this.items.keys()][index] ?? null; }
  getItem(key) { return this.items.get(key) ?? null; }
  setItem(key, value) { this.items.set(key, value); this.writes++; }
  removeItem(key) { if (this.items.delete(key)) this.writes++; }
}
