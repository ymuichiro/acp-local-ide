export class EventFrameTooLarge extends Error {
  constructor() {
    super('イベントが大きすぎるため再同期します。');
    this.name = 'EventFrameTooLarge';
  }
}

export class EventFrames {
  constructor(maxLength = 4 * 1024 * 1024) {
    this.maxLength = maxLength;
    this.buffer = '';
  }

  *push(chunk) {
    this.buffer += chunk;
    let boundary;
    while ((boundary = /\r?\n\r?\n/.exec(this.buffer))) {
      if (boundary.index > this.maxLength) throw new EventFrameTooLarge();
      const block = this.buffer.slice(0, boundary.index);
      this.buffer = this.buffer.slice(boundary.index + boundary[0].length);
      yield block;
    }
    if (this.buffer.length > this.maxLength + 3) throw new EventFrameTooLarge();
  }
}
