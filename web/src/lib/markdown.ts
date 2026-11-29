import { Marked, type TokenizerAndRendererExtension } from 'marked';
import DOMPurify from 'dompurify';

const escape = (s: string) =>
  s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');

function references(projectPath?: string): TokenizerAndRendererExtension[] {
  return [
    {
      name: 'mrRef',
      level: 'inline',
      start: (src) => src.match(/(?:^|[\s(])!\d/)?.index,
      tokenizer(src) {
        const m = /^!(\d+)/.exec(src);
        if (m && projectPath) return { type: 'mrRef', raw: m[0], iid: m[1] };
        return undefined;
      },
      renderer: (t) => `<a class="gfm-ref" href="/${projectPath}/-/merge_requests/${t.iid}">!${t.iid}</a>`,
    },
    {
      name: 'userRef',
      level: 'inline',
      start: (src) => src.match(/(?:^|[\s(])@[\w.-]/)?.index,
      tokenizer(src) {
        const m = /^@([A-Za-z0-9_][A-Za-z0-9_.-]*[A-Za-z0-9_])/.exec(src);
        if (m) return { type: 'userRef', raw: m[0], username: m[1] };
        return undefined;
      },
      renderer: (t) => `<a class="gfm-user" href="/${escape(t.username)}">@${escape(t.username)}</a>`,
    },
  ];
}

const cache = new Map<string, Marked>();

function instance(projectPath?: string): Marked {
  const key = projectPath ?? '';
  let m = cache.get(key);
  if (!m) {
    m = new Marked({ gfm: true, breaks: false });
    m.use({ extensions: references(projectPath) });
    m.use({
      renderer: {
        code({ text, lang }) {
          if (lang?.startsWith('suggestion')) {
            return `<div class="md-suggestion"><div class="md-suggestion-head">Suggested change</div><pre><code>${escape(text)}</code></pre></div>`;
          }
          return `<pre class="code"><code>${escape(text)}</code></pre>`;
        },
        // `Banzai::Filter::VideoLinkFilter` and `AudioLinkFilter`: media "images" play inline.
        image({ href, title, text }) {
          const src = escape(href ?? '');
          const t = title ? ` title="${escape(title)}"` : '';
          if (VIDEO.test(href ?? '')) {
            return `<span class="media-container video-container"><video src="${src}" controls preload="metadata" data-setup="{}"${t}></video><a href="${src}" target="_blank" rel="noopener noreferrer">${escape(text || href || '')}</a></span>`;
          }
          if (AUDIO.test(href ?? '')) {
            return `<span class="media-container audio-container"><audio src="${src}" controls preload="metadata"${t}></audio><a href="${src}" target="_blank" rel="noopener noreferrer">${escape(text || href || '')}</a></span>`;
          }
          return `<img src="${src}" alt="${escape(text ?? '')}"${t}>`;
        },
        listitem(item) {
          if (item.task) {
            const box = `<input type="checkbox" disabled${item.checked ? ' checked' : ''}> `;
            return `<li class="task-list-item">${box}${this.parser.parse(item.tokens.filter((t) => t.type !== 'checkbox'))}</li>`;
          }
          return false;
        },
      },
    });
    cache.set(key, m);
  }
  return m;
}

const VIDEO = /\.(mp4|m4v|mov|webm|ogv)(\?|#|$)/i;
const AUDIO = /\.(mp3|oga|ogg|spx|wav)(\?|#|$)/i;

/** The project whose Markdown is rendered: references and upload links resolve against it. */
export interface MarkdownProject {
  id: number;
  path_with_namespace: string;
}

/**
 * Where a repository file's Markdown lives (a README, a `.md` file): its relative links
 * resolve against it, as `Banzai::Filter::RepositoryLinkFilter` does: images and media to
 * `/-/raw/` (which the browser loads with its session), other links to `/-/blob/`.
 */
export interface MarkdownFile {
  ref: string;
  /** The file's directory in the repository, without slashes at either end. */
  dir: string;
}

let fileBase: { project: string; file: MarkdownFile } | undefined;

function resolveRelative(target: string, kind: 'raw' | 'blob'): string | null {
  if (!fileBase || !target || /^([a-z][a-z0-9+.-]*:|\/|#|\?)/i.test(target)) return null;
  const [pathPart, suffix = ''] = target.split(/(?=[?#])/, 2);
  const parts = (fileBase.file.dir ? fileBase.file.dir.split('/') : []).concat(pathPart.split('/'));
  const out: string[] = [];
  for (const p of parts) {
    if (p === '' || p === '.') continue;
    if (p === '..') out.pop();
    else out.push(p);
  }
  return `/${fileBase.project}/-/${kind}/${fileBase.file.ref}/${out.join('/')}${suffix}`;
}

// Upload links (`/uploads/<secret>/<name>`, what the uploads API returns) point at
// `/-/project/<id>/uploads/...`, where GitLab serves them, as its Markdown renderer does.
let uploadsProject: number | undefined;
DOMPurify.addHook('afterSanitizeAttributes', (node) => {
  if (!(node instanceof Element)) return;
  for (const attr of ['href', 'src']) {
    const v = node.getAttribute(attr);
    if (!v) continue;
    if (uploadsProject !== undefined && v.startsWith('/uploads/')) {
      node.setAttribute(attr, `/-/project/${uploadsProject}${v}`);
      continue;
    }
    // Images and media load the file itself; a link around an image (or a media fallback link)
    // does too; other links open the file's page.
    const raw = attr === 'src' || node.querySelector('img') !== null || !!node.parentElement?.classList.contains('media-container');
    const resolved = resolveRelative(v, raw ? 'raw' : 'blob');
    if (resolved) node.setAttribute(attr, resolved);
  }
});

/** Renders GitLab-flavoured Markdown (close enough for reading) to sanitized HTML. */
export function renderMarkdown(src: string, project?: MarkdownProject, file?: MarkdownFile): string {
  const html = instance(project?.path_with_namespace).parse(src ?? '', { async: false }) as string;
  uploadsProject = project?.id;
  fileBase = project && file ? { project: project.path_with_namespace, file } : undefined;
  try {
    return DOMPurify.sanitize(html, { ADD_ATTR: ['target', 'controls', 'preload', 'data-setup'], ADD_TAGS: ['video', 'audio'] });
  } finally {
    uploadsProject = undefined;
    fileBase = undefined;
  }
}

/** Removes ```suggestion blocks (they are shown separately with an Apply button). */
export function stripSuggestions(src: string): string {
  return src.replace(/```suggestion[^\n]*\n[\s\S]*?```\n?/g, '').trim();
}
