export function createSubmissionGuard(onChange) {
  let busy = false;
  return {
    isBusy: () => busy,
    async run(action) {
      if (busy) return false;
      busy = true;
      try {
        onChange();
        await action();
        return true;
      } finally {
        busy = false;
        onChange();
      }
    }
  };
}

export async function discardPendingSubmission({ guard, current, confirm, discard }) {
  if (guard.isBusy()) return false;
  const submission = current();
  if (!submission || !(await confirm()) || guard.isBusy() || current() !== submission) return false;
  discard();
  return true;
}
