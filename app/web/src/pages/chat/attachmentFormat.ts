export type DocumentFormat =
  | 'text' | 'markdown' | 'json' | 'csv' | 'tsv' | 'pdf'
  | 'docx' | 'xlsx' | 'pptx' | 'odt' | 'ods' | 'odp' | 'zip';

const formats = new Map<string, DocumentFormat>();
function register(format: DocumentFormat, aliases: string) {
  for (const alias of [format, ...aliases.split(/\s+/)]) formats.set(alias, format);
}

register('markdown', 'md mdx mkd mdown text/markdown text/x-markdown');
register('csv', 'text/csv application/csv');
register('tsv', 'text/tab-separated-values');
register('json', 'application/json');
register('pdf', 'application/pdf');
register('docx', 'application/vnd.openxmlformats-officedocument.wordprocessingml.document');
register('xlsx', 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet');
register('pptx', 'application/vnd.openxmlformats-officedocument.presentationml.presentation');
register('odt', 'application/vnd.oasis.opendocument.text');
register('ods', 'application/vnd.oasis.opendocument.spreadsheet');
register('odp', 'application/vnd.oasis.opendocument.presentation');
register('zip', 'application/zip application/x-zip-compressed');
register('text', `
  txt log jsonl ndjson jsonc json5 yaml yml toml xml html htm xhtml css scss less sass
  ini conf cfg properties env gitignore dockerignore editorconfig diff patch sql graphql
  ts tsx js jsx mjs cjs mts cts vue svelte astro py pyw ipynb rb php java kt kts swift rs go
  c h cc cpp cxx hpp cs m mm r lua dart scala pl pm sh bash zsh fish ps1 bat cmd
  tex rst org adoc srt vtt ass lrc ics vcf proto gradle cmake lock
  readme license changelog dockerfile makefile gemfile procfile
  application/xml application/javascript application/x-javascript application/typescript
  application/x-sh application/x-yaml application/yaml application/toml application/x-ndjson
  application/sql application/x-httpd-php
`.trim());

export function documentFormat(name: string, mimeType: string): DocumentFormat | null {
  const mime = mimeType.split(';')[0].trim().toLowerCase();
  const filename = name.trim().toLowerCase();
  const ext = filename.slice(filename.lastIndexOf('.') + 1);
  return formats.get(ext) ?? formats.get(mime)
    ?? (mime.startsWith('text/') || /\+(json|xml)$/.test(mime) ? 'text' : null);
}

const mediaTypes = new Map(Object.entries({
  jpg: 'image/jpeg', jpeg: 'image/jpeg', png: 'image/png', svg: 'image/svg+xml',
  gif: 'image/gif', bmp: 'image/bmp', webp: 'image/webp', avif: 'image/avif',
  mp3: 'audio/mpeg', wav: 'audio/wav', aac: 'audio/aac', m4a: 'audio/mp4',
  flac: 'audio/flac', ogg: 'audio/ogg', opus: 'audio/ogg',
  mp4: 'video/mp4', m4v: 'video/mp4', mov: 'video/quicktime', webm: 'video/webm',
}));

export function mediaMime(name: string, mimeType: string): string {
  const mime = mimeType.split(';')[0].trim().toLowerCase();
  if (mime !== '' && mime !== 'application/octet-stream') return mimeType;
  return mediaTypes.get(name.slice(name.lastIndexOf('.') + 1).toLowerCase()) ?? mimeType;
}
