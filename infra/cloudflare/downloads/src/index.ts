// Caching front for NiumaTerm GitHub Release artifacts (/<tag>/<asset>).
// Limits requests to two strict path segments so the worker cannot act as an
// open proxy, and forwards Range headers for resumable downloads.

const RELEASE_PREFIX = 'https://github.com/f32y/NiumaTerm/releases/download/'
const SEGMENT = /^[A-Za-z0-9._-]+$/
const CACHE_TTL_SECONDS = 86400

export default {
  async fetch(request: Request): Promise<Response> {
    if (request.method !== 'GET' && request.method !== 'HEAD') {
      return new Response('expected GET or HEAD\n', {
        status: 405,
        headers: { Allow: 'GET, HEAD' },
      })
    }

    const segments = new URL(request.url).pathname.split('/').slice(1)
    if (segments.length !== 2 || !segments.every((segment) => SEGMENT.test(segment))) {
      return new Response('not found\n', { status: 404 })
    }
    const [tag, asset] = segments

    const headers = new Headers()
    const range = request.headers.get('Range')
    if (range) {
      headers.set('Range', range)
    }

    const upstream = await fetch(`${RELEASE_PREFIX}${tag}/${asset}`, {
      method: request.method,
      headers,
      cf: { cacheEverything: true, cacheTtl: CACHE_TTL_SECONDS },
    })

    const response = new Response(upstream.body, upstream)
    response.headers.set('Cache-Control', `public, max-age=${CACHE_TTL_SECONDS}`)
    return response
  },
}
