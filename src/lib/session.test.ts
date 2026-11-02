import { describe, expect, it } from "vitest";
import { isFirstLaunch, statusOf, tabStatus } from "./session.ts";
import type { Buffer } from "./layout.ts";

describe("isFirstLaunch", () => {
  it("is true when nothing was ever saved", () => {
    expect(isFirstLaunch({ open: [], active: null, theme: null })).toBe(true);
  });
  it("is false for a session with notes open", () => {
    expect(isFirstLaunch({ open: ["a.md"], active: "a.md", theme: null })).toBe(false);
  });
  it("is false for a session whose panes are empty — the pane was emptied on purpose", () => {
    expect(
      isFirstLaunch({
        open: [],
        active: null,
        theme: null,
        layout: { id: "g", kind: "group", tabs: [], active: null, mode: "edit" },
      })
    ).toBe(false);
  });
  it("tolerates a session file from before `open` existed", () => {
    expect(isFirstLaunch({ active: null, theme: null } as never)).toBe(true);
  });
});

describe("tabStatus", () => {
  const buf = (extra: Partial<Buffer> = {}): Buffer => ({ name: "a.md", content: "x", dirty: false, disk: "x", ...extra });
  it("is null for a clean note", () => {
    expect(tabStatus(buf())).toBe(null);
  });
  it("names the most pressing state", () => {
    expect(tabStatus(buf({ dirty: true, conflict: { disk: "y" } }))).toBe("conflict");
    expect(tabStatus(buf({ dirty: true, gone: true }))).toBe("gone");
    expect(tabStatus(buf({ dirty: true, error: "EACCES" }))).toBe("error");
    expect(tabStatus(buf({ dirty: true, changed: [3] }))).toBe("edited");
    expect(tabStatus(buf({ dirty: true }))).toBe("unsaved");
  });
  it("doesn't count an empty list of changed lines", () => {
    expect(tabStatus(buf({ changed: [] }))).toBe(null);
  });
});

describe("statusOf", () => {
  it("lists only the notes that need a look, and never a draft", () => {
    const buffers: Buffer[] = [
      { name: "a.md", content: "", dirty: false, disk: "" },
      { name: "b.md", content: "", dirty: true, disk: "" },
      { name: "draft:1", content: "", dirty: true, disk: "", draft: { folder: "", ext: "md" } },
    ];
    expect(statusOf(buffers)).toEqual({ "b.md": "unsaved" });
  });
});
