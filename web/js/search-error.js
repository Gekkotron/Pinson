// What the Search page shows when one section's search fails: a title, one plain sentence, an
// icon and, folded under "Details", the server's own text for when it says more.

const AGAIN = 'Try again in a moment.';

/** `{ title, text, detail, icon }` for an ApiError from `GET /api/search?kind=<kind>`. */
export function searchErrorInfo(err, kind) {
  const status = (err && err.status) || 0;
  const message = String((err && err.message) || '').replace(/^search failed:\s*/, '').trim();
  const title = `Couldn't search ${kind}`;
  if (err && err.status === 0) {
    return {
      title: "Can't reach Pinson",
      text: 'Check that this device is on the home network, then try again.',
      detail: '',
      icon: 'cloudOff',
    };
  }
  if (status === 400 && message) return { title, text: message, detail: '', icon: 'search' };
  if (status === 502) {
    return { title, text: `YouTube Music sent an answer Pinson couldn't read. ${AGAIN}`, detail: message, icon: 'cloudOff' };
  }
  if (status === 504) {
    return { title, text: `YouTube Music took too long to answer. ${AGAIN}`, detail: message, icon: 'cloudOff' };
  }
  return { title, text: `Something went wrong on the server. ${AGAIN}`, detail: message, icon: 'cloudOff' };
}
