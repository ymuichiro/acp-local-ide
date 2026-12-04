export function createMarkdown({ el, copyButton }) {
  function safeInline(target, text, depth = 0) {
    if (depth > 3) {
      target.append(document.createTextNode(text));
      return;
    }
    const pattern = /(`[^`\n]+`|\*\*[^*\n]+\*\*|\[[^\]\n]+\]\(https?:\/\/[^\s)]+\))/g;
    let end = 0;
    for (const match of text.matchAll(pattern)) {
      target.append(document.createTextNode(text.slice(end, match.index)));
      const value = match[0];
      if (value.startsWith('`')) target.append(el('code', '', value.slice(1, -1)));
      else if (value.startsWith('**')) {
        const bold = el('strong');
        safeInline(bold, value.slice(2, -2), depth + 1);
        target.append(bold);
      } else {
        const split = value.indexOf('](');
        const link = el('a', '', value.slice(1, split));
        let uri;
        try {
          uri = new URL(value.slice(split + 2, -1));
        } catch {
          target.append(document.createTextNode(value));
          end = match.index + value.length;
          continue;
        }
        if (['http:', 'https:'].includes(uri.protocol)) {
          link.href = uri.href;
          link.target = '_blank';
          link.rel = 'noopener noreferrer';
          target.append(link);
        } else target.append(document.createTextNode(value));
      }
      end = match.index + value.length;
    }
    target.append(document.createTextNode(text.slice(end)));
  }

  return function markdown(text) {
    const fragment = document.createDocumentFragment();
    const lines = text.split('\n');
    let index = 0;
    while (index < lines.length) {
      const line = lines[index];
      if (/^\s*```/.test(line)) {
        const language = line.trim().slice(3).trim();
        index++;
        const code = [];
        while (index < lines.length && !/^\s*```/.test(lines[index])) code.push(lines[index++]);
        if (index < lines.length) index++;
        const block = el('div', 'code-block');
        const head = el('div', 'code-head', language || 'code');
        const button = copyButton(code.join('\n'));
        head.append(button);
        block.append(head, el('pre', '', code.join('\n')));
        fragment.append(block);
        continue;
      }
      if (!line.trim()) {
        index++;
        continue;
      }
      if (index + 1 < lines.length && line.includes('|') && /^\s*\|?\s*:?-{3,}/.test(lines[index + 1])) {
        const table = el('table');
        const cells = (s) => s.trim().replace(/^\|/, '').replace(/\|$/, '').split('|');
        const heading = el('tr');
        for (const cell of cells(line)) {
          const th = el('th');
          safeInline(th, cell.trim());
          heading.append(th);
        }
        const thead = el('thead');
        thead.append(heading);
        table.append(thead);
        index += 2;
        const body = el('tbody');
        while (index < lines.length && lines[index].includes('|') && lines[index].trim()) {
          const tr = el('tr');
          for (const cell of cells(lines[index++])) {
            const td = el('td');
            safeInline(td, cell.trim());
            tr.append(td);
          }
          body.append(tr);
        }
        table.append(body);
        const scroll = el('div', 'table-scroll');
        scroll.append(table);
        fragment.append(scroll);
        continue;
      }
      const heading = /^(#{1,4})\s+(.+)$/.exec(line);
      if (heading) {
        const node = el(`h${Math.min(4, heading[1].length + 1)}`);
        safeInline(node, heading[2]);
        fragment.append(node);
        index++;
        continue;
      }
      if (/^\s*[-*]\s+/.test(line) || /^\s*\d+\.\s+/.test(line)) {
        const ordered = /^\s*\d+\.\s+/.test(line);
        const list = el(ordered ? 'ol' : 'ul');
        const pattern = ordered ? /^\s*\d+\.\s+/ : /^\s*[-*]\s+/;
        while (index < lines.length && pattern.test(lines[index])) {
          const item = el('li');
          safeInline(item, lines[index++].replace(pattern, ''));
          list.append(item);
        }
        fragment.append(list);
        continue;
      }
      if (/^>\s?/.test(line)) {
        const quote = el('blockquote');
        safeInline(quote, line.replace(/^>\s?/, ''));
        fragment.append(quote);
        index++;
        continue;
      }
      const paragraph = [line];
      index++;
      while (
        index < lines.length &&
        lines[index].trim() &&
        !/^\s*(?:```|#{1,4}\s|[-*]\s|\d+\.\s|>)/.test(lines[index]) &&
        !(lines[index].includes('|') && /:?-{3,}/.test(lines[index + 1] ?? ''))
      )
        paragraph.push(lines[index++]);
      const p = el('p');
      safeInline(p, paragraph.join('\n'));
      fragment.append(p);
    }
    return fragment;
  };
}
