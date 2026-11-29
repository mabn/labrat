import { useRef, useState, type ClipboardEvent, type DragEvent, type KeyboardEvent, type RefObject } from 'react';
import { api } from '../api/client';
import { Icon } from './Icon';
import { errorText, useToast } from './ui';

interface Upload {
  markdown: string;
}

/**
 * A Markdown textarea that takes files: attach them with the button, paste them or drop them
 * on it. Each goes to `POST /projects/:id/uploads` and its Markdown is inserted at the cursor,
 * as GitLab's editor does.
 */
export function MarkdownArea({
  projectId,
  value,
  onChange,
  textareaRef,
  rows,
  placeholder,
  autoFocus,
  onKeyDown,
}: {
  projectId: number;
  value: string;
  onChange: (value: string) => void;
  textareaRef?: RefObject<HTMLTextAreaElement | null>;
  rows?: number;
  placeholder?: string;
  autoFocus?: boolean;
  onKeyDown?: (e: KeyboardEvent<HTMLTextAreaElement>) => void;
}) {
  const own = useRef<HTMLTextAreaElement>(null);
  const ref = textareaRef ?? own;
  const input = useRef<HTMLInputElement>(null);
  const latest = useRef(value);
  latest.current = value;
  const [pending, setPending] = useState(0);
  const [over, setOver] = useState(false);
  const toast = useToast();

  const upload = async (files: File[]) => {
    if (!files.length) return;
    let at = ref.current?.selectionEnd ?? latest.current.length;
    setPending((n) => n + files.length);
    for (const file of files) {
      try {
        const form = new FormData();
        form.append('file', file, file.name || 'image.png');
        const up = await api.post<Upload>(`/projects/${projectId}/uploads`, form);
        const cur = latest.current;
        const before = at > 0 && cur[at - 1] !== '\n' ? '\n' : '';
        const text = `${before}${up.markdown}\n`;
        const next = cur.slice(0, at) + text + cur.slice(at);
        at += text.length;
        latest.current = next;
        onChange(next);
        const pos = at;
        setTimeout(() => ref.current?.setSelectionRange(pos, pos));
      } catch (e) {
        toast(`Couldn't upload ${file.name}: ${errorText(e)}`, true);
      } finally {
        setPending((n) => n - 1);
      }
    }
  };

  const onPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const files = [...e.clipboardData.files];
    if (files.length) {
      e.preventDefault();
      upload(files);
    }
  };
  const onDrop = (e: DragEvent) => {
    setOver(false);
    if (!e.dataTransfer.files.length) return;
    e.preventDefault();
    upload([...e.dataTransfer.files]);
  };
  const onDragOver = (e: DragEvent) => {
    if (![...e.dataTransfer.types].includes('Files')) return;
    e.preventDefault();
    setOver(true);
  };

  return (
    <div className={`md-area${over ? ' md-area-over' : ''}`} onDrop={onDrop} onDragOver={onDragOver} onDragLeave={() => setOver(false)}>
      <textarea ref={ref} rows={rows} value={value} placeholder={placeholder} autoFocus={autoFocus} onChange={(e) => onChange(e.target.value)} onPaste={onPaste} onKeyDown={onKeyDown} />
      <div className="md-area-bar">
        <button type="button" className="md-area-attach" onClick={() => input.current?.click()}>
          <Icon name="upload" size={14} /> Attach a file
        </button>
        {pending > 0 && <span className="subtle">Uploading {pending === 1 ? 'a file' : `${pending} files`}…</span>}
        <span className="spacer" />
        <span className="subtle">or paste or drop files here</span>
        <input
          ref={input}
          type="file"
          multiple
          hidden
          onChange={(e) => {
            upload([...(e.target.files ?? [])]);
            e.target.value = '';
          }}
        />
      </div>
    </div>
  );
}
