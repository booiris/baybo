import Papa from 'papaparse';
import { unzipSync } from 'fflate';

import type { DocumentFormat } from './attachmentFormat';

const MAX_TEXT = 256 * 1024;
const MAX_ARCHIVE = 12 * 1024 * 1024;
const MAX_XML = 4 * 1024 * 1024;
const MAX_ROWS = 200;
const MAX_COLUMNS = 40;
const MAX_PARTS = 100;
const MAX_RICH_TEXT = 64 * 1024;

export interface PreviewPage {
  title: string;
  text: string;
  formatted?: string;
  rows?: string[][];
  markdown?: boolean;
  clipped: boolean;
}

export function previewLimit(format: DocumentFormat): number {
  switch (format) {
    case 'pdf': return 32 * 1024 * 1024;
    case 'docx': case 'xlsx': case 'pptx': case 'odt': case 'ods': case 'odp': case 'zip':
      return MAX_ARCHIVE;
    default: return MAX_TEXT;
  }
}

function decode(bytes: Uint8Array, mime: string, truncated: boolean): string {
  const encoding = bytes[0] === 0xff && bytes[1] === 0xfe ? 'utf-16le'
    : bytes[0] === 0xfe && bytes[1] === 0xff ? 'utf-16be'
    : /charset\s*=\s*["']?([\w-]+)/i.exec(mime)?.[1] ?? 'utf-8';
  const read = (label: string) => new TextDecoder(label, { fatal: true }).decode(bytes, { stream: truncated });
  let text;
  try {
    text = read(encoding);
  } catch {
    text = read('gb18030');
  }
  if (text.includes('\0')) throw new Error('Binary content');
  return text;
}

function table(title: string, rows: string[][], text?: string): PreviewPage {
  const clipped = rows.length > MAX_ROWS || rows.some(row => row.length > MAX_COLUMNS);
  const visible = rows.slice(0, MAX_ROWS).map(row => row.slice(0, MAX_COLUMNS));
  return { title, rows: visible, text: text ?? visible.map(row => row.join('\t')).join('\n'), clipped };
}

function prose(title: string, text: string): PreviewPage {
  return { title, text: text.slice(0, MAX_TEXT), clipped: text.length > MAX_TEXT };
}

function elements(root: Document | Element, name: string) {
  return Array.from(root.getElementsByTagNameNS('*', name));
}

function xlsxRow(row: Element, strings: string[]): string[] {
  const cells: string[] = [];
  for (const cell of elements(row, 'c')) {
    const letters = /^[A-Z]+/.exec(cell.getAttribute('r') ?? '')?.[0] ?? '';
    let column = 0;
    for (const char of letters) column = column * 26 + char.charCodeAt(0) - 64;
    while (cells.length < Math.min(column - 1, MAX_COLUMNS)) cells.push('');
    const value = elements(cell, 'v')[0]?.textContent ?? cell.textContent;
    cells.push(cell.getAttribute('t') === 's' ? strings[Number(value)] ?? '' : value);
    if (cells.length > MAX_COLUMNS) break;
  }
  return cells;
}

const parts = {
  docx: /^word\/document\.xml$/,
  xlsx: /^xl\/(sharedStrings|worksheets\/sheet\d+)\.xml$/,
  pptx: /^ppt\/slides\/slide\d+\.xml$/,
  odt: /^content\.xml$/,
  ods: /^content\.xml$/,
  odp: /^content\.xml$/,
  zip: null,
};

function archive(format: keyof typeof parts, bytes: Uint8Array): PreviewPage[] {
  const listing: string[][] = [];
  let remaining = MAX_XML;
  let count = 0;
  const entries = unzipSync(bytes, {
    filter(entry) {
      if (format === 'zip') {
        if (listing.length < MAX_ROWS) listing.push([entry.name, String(entry.originalSize)]);
        return false;
      }
      if (!parts[format].test(entry.name)) return false;
      remaining -= Math.max(entry.originalSize, entry.size);
      if (remaining < 0 || ++count > MAX_PARTS) throw new Error('Document too large');
      return true;
    },
  });
  if (format === 'zip') return [table('Archive', [['File', 'Bytes'], ...listing])];

  function xml(name: string) {
    const text = new TextDecoder().decode(entries[name]);
    if (/<!DOCTYPE/i.test(text)) throw new Error('Unsupported XML');
    const doc = new DOMParser().parseFromString(text, 'application/xml');
    if (doc.querySelector('parsererror')) throw new Error('Invalid document');
    return doc;
  }
  const names = Object.keys(entries).sort((a, b) => a.localeCompare(b, 'en', { numeric: true }));
  if (names.length === 0) throw new Error('Missing document');
  if (format === 'xlsx') {
    const shared = 'xl/sharedStrings.xml';
    const strings = names.includes(shared) ? elements(xml(shared), 'si').map(el => el.textContent) : [];
    return names.filter(name => name !== shared).map((name, index) => {
      const rows = elements(xml(name), 'row').slice(0, MAX_ROWS + 1);
      return table('Sheet ' + String(index + 1), rows.map(row => xlsxRow(row, strings)));
    });
  }
  const paragraphs = (root: Document | Element) => elements(root, 'p').map(p => p.textContent).join('\n');
  if (format === 'pptx') return names.map((name, i) => prose('Slide ' + String(i + 1), paragraphs(xml(name))));
  const doc = xml(names[0]);
  if (format === 'odp') return elements(doc, 'page').slice(0, MAX_PARTS).map((page, i) =>
    prose('Slide ' + String(i + 1), paragraphs(page)));
  if (format === 'ods') return elements(doc, 'table').slice(0, MAX_PARTS).map((sheet, i) => {
    const rows = elements(sheet, 'table-row').slice(0, MAX_ROWS + 1);
    return table(sheet.getAttribute('table:name') ?? 'Sheet ' + String(i + 1),
      rows.map(row => elements(row, 'table-cell').slice(0, MAX_COLUMNS + 1).map(cell => cell.textContent)));
  });
  return [prose('Document text', paragraphs(doc))];
}

export function readDocument(format: Exclude<DocumentFormat, 'pdf'>, bytes: Uint8Array, mime: string, truncated: boolean) {
  if (format in parts) {
    if (truncated) throw new Error('Archive too large');
    const pages = archive(format as keyof typeof parts, bytes);
    if (pages.length === 0) throw new Error('Empty document');
    return pages;
  }
  const text = decode(bytes, mime, truncated);
  if (format === 'csv' || format === 'tsv') {
    const { data } = Papa.parse<string[]>(text, {
      delimiter: format === 'tsv' ? '\t' : ',', skipEmptyLines: true, preview: MAX_ROWS + 1,
    });
    const page = table('Table', data, text);
    page.clipped ||= truncated;
    return [page];
  }
  const page = prose('Text', text);
  if (format === 'json' && !truncated && text.length <= MAX_RICH_TEXT) {
    try {
      const formatted = JSON.stringify(JSON.parse(text), null, 2);
      if (formatted.length <= MAX_TEXT && formatted !== text) page.formatted = formatted;
    } catch {
      // Raw text stays readable even when a JSON file is incomplete.
    }
  }
  page.clipped ||= truncated;
  page.markdown = format === 'markdown' && !truncated && text.length <= MAX_RICH_TEXT;
  return [page];
}
