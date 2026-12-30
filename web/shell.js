// The command line as a shell would split it, for the little a playground
// needs: words, quotes and backslashes.

/** The arguments after `scanio`. Throws an Error with a text for the user. */
export function split(line) {
  const words = [];
  let word = null, i = 0;
  const text = line.replace(/\\\r?\n/g, " ").trim();
  while (i < text.length) {
    const c = text[i];
    if (/\s/.test(c)) { if (word !== null) words.push(word); word = null; i++; continue; }
    if (c === "|" || c === ";" || c === "&") throw new Error(`"${c}" needs a real shell. Here one scanio command runs at a time.`);
    if (c === ">" || c === "<") throw new Error(`Put the condition in quotes, such as --where "amount > 900". Without them a shell writes to a file.`);
    word ??= "";
    if (c === "'" || c === '"') {
      let j = i + 1;
      for (; j < text.length && text[j] !== c; j++) {
        if (c === '"' && text[j] === "\\" && /["\\$`]/.test(text[j + 1] ?? "")) j++;
        word += text[j];
      }
      if (j >= text.length) throw new Error(`A ${c} is not closed.`);
      i = j + 1;
    } else if (c === "\\" && i + 1 < text.length) { word += text[i + 1]; i += 2; }
    else { word += c; i++; }
  }
  if (word !== null) words.push(word);
  if (words[0] === "scanio") words.shift();
  return words;
}

/** `text` as one word of a command line. */
export function quote(text) {
  return /^[\w.,:/@%+=\u0080-\uffff-]+$/.test(text) ? text : `"${text.replace(/["\\$`]/g, "\\$&")}"`;
}

/** A file name as an argument that is not taken for a command, an option or a pipe. */
export function fileArgument(name) {
  return quote(/^(stats|freq|top|-.*)$/.test(name) ? `./${name}` : name);
}
