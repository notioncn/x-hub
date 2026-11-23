'use strict'

/**
 * webclip.fetch：抓一个公开网页，返回标题/描述/正文。
 *
 * 这是后端自己的能力，不需要 manifest 的 network 权限（network 只管对外监听）。
 * 但它天然是一个 SSRF 入口，所以做三道闸：
 *   1. 只放行 http/https，禁 URL 内嵌凭据；
 *   2. DNS 解析后逐个地址校验，私网/回环/链路本地/组播一律拒绝（含重定向的每一跳）；
 *   3. 大小 2 MiB、单次 8s 超时、最多 3 次重定向，只接受 text/html 与 text/plain。
 */

const dns = require('node:dns/promises')
const net = require('node:net')

const MAX_BYTES = 2 * 1024 * 1024
const REQUEST_TIMEOUT_MS = 8000
const MAX_REDIRECTS = 3
const MAX_CHARS_DEFAULT = 4000

class WebclipError extends Error {
  constructor(code, message) {
    super(message)
    this.name = 'WebclipError'
    this.code = code
  }
}

function ipv4ToInt(ip) {
  const parts = ip.split('.').map(Number)
  if (parts.length !== 4 || parts.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) return null
  return ((parts[0] << 24) >>> 0) + (parts[1] << 16) + (parts[2] << 8) + parts[3]
}

function inCidr(ip, base, bits) {
  const value = ipv4ToInt(ip)
  const start = ipv4ToInt(base)
  if (value === null || start === null) return false
  const mask = bits === 0 ? 0 : (~0 << (32 - bits)) >>> 0
  return (value & mask) === (start & mask)
}

const PRIVATE_V4 = [
  ['0.0.0.0', 8],
  ['10.0.0.0', 8],
  ['100.64.0.0', 10],
  ['127.0.0.0', 8],
  ['169.254.0.0', 16],
  ['172.16.0.0', 12],
  ['192.0.0.0', 24],
  ['192.0.2.0', 24],
  ['192.168.0.0', 16],
  ['198.18.0.0', 15],
  ['198.51.100.0', 24],
  ['203.0.113.0', 24],
  ['224.0.0.0', 4],
  ['240.0.0.0', 4],
]

function isPrivateIp(ip) {
  if (net.isIPv4(ip)) return PRIVATE_V4.some(([base, bits]) => inCidr(ip, base, bits))
  if (net.isIPv6(ip)) {
    const lower = ip.toLowerCase()
    if (lower === '::' || lower === '::1') return true
    if (lower.startsWith('::ffff:')) return isPrivateIp(lower.slice('::ffff:'.length))
    if (lower.startsWith('fe80') || lower.startsWith('fc') || lower.startsWith('fd')) return true
    if (lower.startsWith('ff')) return true
    return false
  }
  return false
}

function parseUrl(raw) {
  let url
  try {
    url = new URL(String(raw))
  } catch {
    throw new WebclipError('INVALID_URL', `不是合法 URL: ${raw}`)
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    throw new WebclipError('INVALID_URL', `只支持 http/https，收到 ${url.protocol}`)
  }
  if (url.username || url.password) {
    throw new WebclipError('INVALID_URL', 'URL 不允许内嵌用户名/口令')
  }
  return url
}

/** 域名解析 + 私网校验；IP 字面量直接校验，不查 DNS。 */
async function assertPublicHost(url) {
  const host = url.hostname.replace(/^\[|\]$/g, '')
  if (net.isIP(host)) {
    if (isPrivateIp(host)) {
      throw new WebclipError('BLOCKED_HOST', `拒绝访问内网地址 ${host}`)
    }
    return host
  }
  if (host === 'localhost' || host.endsWith('.localhost') || host.endsWith('.local')) {
    throw new WebclipError('BLOCKED_HOST', `拒绝访问本机域名 ${host}`)
  }
  let records
  try {
    records = await dns.lookup(host, { all: true, verbatim: true })
  } catch (error) {
    throw new WebclipError('DNS_FAILED', `域名解析失败 ${host}: ${error.message}`)
  }
  if (!records.length) throw new WebclipError('DNS_FAILED', `域名无解析结果 ${host}`)
  for (const record of records) {
    if (isPrivateIp(record.address)) {
      throw new WebclipError('BLOCKED_HOST', `${host} 解析到内网地址 ${record.address}`)
    }
  }
  return records[0].address
}

function decodeEntities(input) {
  const named = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'", nbsp: ' ' }
  return input
    .replace(/&#x([0-9a-f]+);/gi, (_, hex) => String.fromCodePoint(parseInt(hex, 16)))
    .replace(/&#(\d+);/g, (_, dec) => String.fromCodePoint(Number(dec)))
    .replace(/&([a-z]+);/gi, (match, name) => named[name.toLowerCase()] ?? match)
}

function firstMatch(html, regexes) {
  for (const regex of regexes) {
    const match = regex.exec(html)
    if (match && match[1] && match[1].trim()) return decodeEntities(match[1].trim())
  }
  return ''
}

function metaContent(html, key) {
  const quoted = key.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  return firstMatch(html, [
    new RegExp(`<meta[^>]+(?:property|name)=["']${quoted}["'][^>]*content=["']([^"']*)["']`, 'i'),
    new RegExp(`<meta[^>]+content=["']([^"']*)["'][^>]*(?:property|name)=["']${quoted}["']`, 'i'),
  ])
}

/** 从 HTML 里抽标题、描述与正文文本。纯字符串处理，无 DOM 依赖。 */
function extract(html, options = {}) {
  const maxChars = Number.isFinite(options.maxChars) ? options.maxChars : MAX_CHARS_DEFAULT
  const title =
    metaContent(html, 'og:title') ||
    metaContent(html, 'twitter:title') ||
    firstMatch(html, [/<title[^>]*>([\s\S]*?)<\/title>/i])
  const description =
    metaContent(html, 'og:description') || metaContent(html, 'description') || metaContent(html, 'twitter:description')
  const siteName = metaContent(html, 'og:site_name')
  const publishedAt = metaContent(html, 'article:published_time') || metaContent(html, 'og:updated_time')

  const body = html
    .replace(/<!--[\s\S]*?-->/g, ' ')
    .replace(/<(script|style|noscript|template|svg|canvas|head)[\s\S]*?<\/\1>/gi, ' ')
    .replace(/<(nav|footer|aside|form|button|select)[\s\S]*?<\/\1>/gi, ' ')

  const text = decodeEntities(
    body
      .replace(/<br\s*\/?>/gi, '\n')
      .replace(/<\/(p|div|li|tr|h[1-6]|blockquote|pre|section|article)>/gi, '\n')
      .replace(/<[^>]+>/g, ' '),
  )
    .replace(/[ \t\u00a0]+/g, ' ')
    .replace(/\n{3,}/g, '\n\n')
    .trim()

  const truncated = text.length > maxChars
  return {
    title,
    description,
    siteName,
    publishedAt,
    text: truncated ? text.slice(0, maxChars) : text,
    textLength: text.length,
    truncated,
  }
}

async function readCapped(response) {
  const declared = Number(response.headers.get('content-length') || 0)
  if (declared > MAX_BYTES) {
    throw new WebclipError('TOO_LARGE', `响应体 ${declared} 字节，超过 ${MAX_BYTES} 上限`)
  }
  if (!response.body) return ''
  const reader = response.body.getReader()
  const chunks = []
  let total = 0
  for (;;) {
    const { done, value } = await reader.read()
    if (done) break
    total += value.byteLength
    if (total > MAX_BYTES) {
      await reader.cancel()
      throw new WebclipError('TOO_LARGE', `响应体超过 ${MAX_BYTES} 字节上限`)
    }
    chunks.push(value)
  }
  const merged = new Uint8Array(total)
  let offset = 0
  for (const chunk of chunks) {
    merged.set(chunk, offset)
    offset += chunk.byteLength
  }
  return new TextDecoder('utf-8', { fatal: false }).decode(merged)
}

/** 抓取并抽取。返回 { url, finalUrl, status, ... }。 */
async function fetchPage(rawUrl, options = {}) {
  let url = parseUrl(rawUrl)
  const deadline = Date.now() + (options.timeoutMs || REQUEST_TIMEOUT_MS) * (MAX_REDIRECTS + 1)
  let status = 0
  let response = null

  for (let hop = 0; hop <= MAX_REDIRECTS; hop += 1) {
    await assertPublicHost(url)
    const budget = Math.min(options.timeoutMs || REQUEST_TIMEOUT_MS, Math.max(500, deadline - Date.now()))
    let res
    try {
      res = await fetch(url, {
        redirect: 'manual',
        signal: AbortSignal.timeout(budget),
        headers: {
          'user-agent': 'DeskLinkAI-Zhihui/0.1 (+local; webclip)',
          accept: 'text/html,application/xhtml+xml,text/plain;q=0.8',
          'accept-language': 'zh-CN,zh;q=0.9,en;q=0.8',
        },
      })
    } catch (error) {
      if (error.name === 'TimeoutError' || error.name === 'AbortError') {
        throw new WebclipError('TIMEOUT', `抓取超时（${budget}ms）：${url.href}`)
      }
      throw new WebclipError('FETCH_FAILED', `抓取失败 ${url.href}: ${error.message}`)
    }

    if (res.status >= 300 && res.status < 400) {
      const location = res.headers.get('location')
      if (!location) throw new WebclipError('FETCH_FAILED', `重定向 ${res.status} 缺少 Location`)
      url = parseUrl(new URL(location, url).href)
      continue
    }
    response = res
    status = res.status
    break
  }

  if (!response) throw new WebclipError('TOO_MANY_REDIRECTS', `重定向超过 ${MAX_REDIRECTS} 次`)

  const contentType = (response.headers.get('content-type') || '').toLowerCase()
  const isTextual = contentType.includes('text/html') || contentType.includes('text/plain') || contentType.includes('application/xhtml')
  if (!isTextual) {
    throw new WebclipError('UNSUPPORTED_CONTENT', `不支持的 content-type: ${contentType || '(空)'}`)
  }

  const body = await readCapped(response)
  const page = contentType.includes('text/html') || contentType.includes('application/xhtml')
    ? extract(body, options)
    : { title: '', description: '', siteName: '', publishedAt: '', text: body.slice(0, options.maxChars || MAX_CHARS_DEFAULT), textLength: body.length, truncated: body.length > (options.maxChars || MAX_CHARS_DEFAULT) }

  return {
    url: rawUrl,
    finalUrl: url.href,
    status,
    contentType,
    bytes: Buffer.byteLength(body, 'utf8'),
    ...page,
    fetchedAt: Date.now(),
  }
}

module.exports = {
  MAX_BYTES,
  MAX_CHARS_DEFAULT,
  REQUEST_TIMEOUT_MS,
  WebclipError,
  isPrivateIp,
  parseUrl,
  extract,
  fetchPage,
}
