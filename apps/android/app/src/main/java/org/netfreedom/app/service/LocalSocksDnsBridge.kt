package org.netfreedom.app.service

import android.util.Log
import java.io.ByteArrayOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.net.HttpURLConnection
import java.net.Inet4Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.URL
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Lightweight local SOCKS5 bridge that sits between hev-socks5-tunnel and ByeDPI (ciadpi).
 * Resolves hostnames via DNS-over-HTTPS (TCP 443) and redirects Discord/Riot CDN suffixes
 * to the fastest reachable Cloudflare Anycast IPv4 so UDP-53 blocks and DNS poisoning
 * cannot break ByeDPI resolution on Android.
 */
class LocalSocksDnsBridge(
    private val upstreamSocksHost: String = "127.0.0.1",
    private val upstreamSocksPort: Int = 1080
) {
    companion object {
        private const val TAG = "LocalSocksDnsBridge"
        private val REDIRECT_SUFFIXES = listOf(
            "discord.com",
            "discord.gg",
            "discord.media",
            "discordapp.com",
            "discordapp.net",
            "discord.dev",
            "discord.new",
            "discord.co",
            "riotcdn.net"
        )
        private val CF_CANDIDATES = listOf(
            "104.16.0.1",
            "172.67.69.50",
            "104.21.86.69",
            "104.26.0.43",
            "104.16.132.229"
        )
        private val DOH_URLS = listOf(
            "https://1.1.1.1/dns-query",
            "https://8.8.8.8/dns-query",
            "https://9.9.9.9/dns-query"
        )
    }

    private val running = AtomicBoolean(false)
    private var serverSocket: ServerSocket? = null
    private val executor = Executors.newCachedThreadPool()
    private val dnsCache = ConcurrentHashMap<String, Pair<ByteArray, Long>>()

    @Volatile
    var port: Int = 0
        private set

    @Volatile
    private var bestCloudflareIp: ByteArray = InetAddress.getByName("104.16.0.1").address

    fun start(): Boolean {
        if (running.get()) return true
        return try {
            val ss = ServerSocket()
            ss.reuseAddress = true
            ss.bind(InetSocketAddress("127.0.0.1", 0))
            serverSocket = ss
            port = ss.localPort
            running.set(true)

            executor.submit { probeBestCloudflareIp() }
            executor.submit { acceptLoop(ss) }
            Log.i(TAG, "LocalSocksDnsBridge listening on 127.0.0.1:$port -> $upstreamSocksHost:$upstreamSocksPort")
            true
        } catch (e: Exception) {
            Log.e(TAG, "Failed to start LocalSocksDnsBridge", e)
            false
        }
    }

    fun stop() {
        running.set(false)
        try {
            serverSocket?.close()
        } catch (_: Exception) {
        }
        serverSocket = null
        dnsCache.clear()
    }

    private fun probeBestCloudflareIp() {
        var bestLatency = Long.MAX_VALUE
        var bestAddr: ByteArray? = null
        for (ip in CF_CANDIDATES) {
            val start = System.currentTimeMillis()
            try {
                Socket().use { s ->
                    s.connect(InetSocketAddress(ip, 443), 1200)
                    val elapsed = System.currentTimeMillis() - start
                    if (elapsed < bestLatency) {
                        bestLatency = elapsed
                        bestAddr = InetAddress.getByName(ip).address
                    }
                }
            } catch (_: Exception) {
            }
        }
        if (bestAddr != null) {
            bestCloudflareIp = bestAddr!!
        }
    }

    private fun acceptLoop(ss: ServerSocket) {
        while (running.get()) {
            try {
                val client = ss.accept()
                executor.submit { handleClient(client) }
            } catch (_: Exception) {
                if (!running.get()) break
            }
        }
    }

    private fun handleClient(client: Socket) {
        var upstream: Socket? = null
        try {
            client.soTimeout = 15000
            val cIn = client.getInputStream()
            val cOut = client.getOutputStream()

            // 1. SOCKS5 greeting from hev-socks5-tunnel
            val ver = cIn.read()
            val nMethods = cIn.read()
            if (ver != 5 || nMethods <= 0) return
            val methods = ByteArray(nMethods)
            readFully(cIn, methods)
            cOut.write(byteArrayOf(0x05, 0x00))
            cOut.flush()

            // 2. SOCKS5 CONNECT request
            val hdr = ByteArray(4)
            readFully(cIn, hdr)
            val cmd = hdr[1].toInt() and 0xFF
            val atyp = hdr[3].toInt() and 0xFF
            if (cmd != 1) return

            val targetBytes: ByteArray
            var outAtyp = atyp
            when (atyp) {
                1 -> {
                    val ip = ByteArray(4)
                    readFully(cIn, ip)
                    targetBytes = ip
                }
                3 -> {
                    val len = cIn.read()
                    if (len <= 0) return
                    val domainBytes = ByteArray(len)
                    readFully(cIn, domainBytes)
                    val host = String(domainBytes, Charsets.UTF_8).lowercase()
                    val resolved = resolveDomain(host)
                    if (resolved != null) {
                        outAtyp = 1
                        targetBytes = resolved
                    } else {
                        val out = ByteArray(1 + len)
                        out[0] = len.toByte()
                        System.arraycopy(domainBytes, 0, out, 1, len)
                        targetBytes = out
                    }
                }
                4 -> {
                    val ip6 = ByteArray(16)
                    readFully(cIn, ip6)
                    targetBytes = ip6
                }
                else -> return
            }

            val portBytes = ByteArray(2)
            readFully(cIn, portBytes)

            // 3. Forward to ByeDPI SOCKS5
            upstream = Socket()
            upstream.connect(InetSocketAddress(upstreamSocksHost, upstreamSocksPort), 5000)
            upstream.soTimeout = 0
            client.soTimeout = 0

            val uIn = upstream.getInputStream()
            val uOut = upstream.getOutputStream()

            uOut.write(byteArrayOf(0x05, 0x01, 0x00))
            uOut.flush()
            val uGreet = ByteArray(2)
            readFully(uIn, uGreet)
            if (uGreet[1] != 0x00.toByte()) return

            val req = ByteArrayOutputStream()
            req.write(byteArrayOf(0x05, 0x01, 0x00, outAtyp.toByte()))
            req.write(targetBytes)
            req.write(portBytes)
            uOut.write(req.toByteArray())
            uOut.flush()

            val uRespHdr = ByteArray(4)
            readFully(uIn, uRespHdr)
            val respTailLen = when (uRespHdr[3].toInt() and 0xFF) {
                1 -> 6
                4 -> 18
                3 -> {
                    val l = uIn.read()
                    if (l < 0) return
                    val tail = ByteArray(l + 2)
                    readFully(uIn, tail)
                    cOut.write(uRespHdr)
                    cOut.write(l)
                    cOut.write(tail)
                    cOut.flush()
                    -1
                }
                else -> return
            }
            if (respTailLen > 0) {
                val tail = ByteArray(respTailLen)
                readFully(uIn, tail)
                cOut.write(uRespHdr)
                cOut.write(tail)
                cOut.flush()
            }

            // 4. Bidirectional relay
            val t1 = executor.submit { relay(cIn, uOut) }
            relay(uIn, cOut)
            t1.cancel(true)
        } catch (_: Exception) {
        } finally {
            try {
                client.close()
            } catch (_: Exception) {
            }
            try {
                upstream?.close()
            } catch (_: Exception) {
            }
        }
    }

    private fun resolveDomain(host: String): ByteArray? {
        if (REDIRECT_SUFFIXES.any { host == it || host.endsWith(".$it") }) {
            return bestCloudflareIp
        }
        val now = System.currentTimeMillis()
        dnsCache[host]?.let { (ip, exp) ->
            if (now < exp) return ip
        }
        val dohIp = resolveViaDoh(host)
        if (dohIp != null) {
            dnsCache[host] = Pair(dohIp, now + 60_000L)
            return dohIp
        }
        return try {
            val addr = InetAddress.getAllByName(host).firstOrNull { it is Inet4Address }?.address
            if (addr != null) {
                dnsCache[host] = Pair(addr, now + 30_000L)
            }
            addr
        } catch (_: Exception) {
            null
        }
    }

    private fun resolveViaDoh(host: String): ByteArray? {
        val query = buildDnsQuery(host) ?: return null
        for (url in DOH_URLS) {
            try {
                val conn = (URL(url).openConnection() as HttpURLConnection).apply {
                    requestMethod = "POST"
                    connectTimeout = 2000
                    readTimeout = 2000
                    doOutput = true
                    setRequestProperty("Content-Type", "application/dns-message")
                    setRequestProperty("Accept", "application/dns-message")
                }
                conn.outputStream.use { it.write(query) }
                if (conn.responseCode == 200) {
                    val resp = conn.inputStream.use { it.readBytes() }
                    val ip = extractFirstIpv4(resp)
                    if (ip != null) return ip
                }
            } catch (_: Exception) {
            }
        }
        return null
    }

    private fun buildDnsQuery(host: String): ByteArray? {
        val out = ByteArrayOutputStream()
        out.write(byteArrayOf(0x4E, 0x46, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00))
        for (label in host.split('.')) {
            val b = label.toByteArray(Charsets.US_ASCII)
            if (b.isEmpty() || b.size > 63) return null
            out.write(b.size)
            out.write(b)
        }
        out.write(0)
        out.write(byteArrayOf(0x00, 0x01, 0x00, 0x01))
        return out.toByteArray()
    }

    private fun extractFirstIpv4(resp: ByteArray): ByteArray? {
        if (resp.size < 12 || (resp[3].toInt() and 0x0F) != 0) return null
        val qd = ((resp[4].toInt() and 0xFF) shl 8) or (resp[5].toInt() and 0xFF)
        val an = ((resp[6].toInt() and 0xFF) shl 8) or (resp[7].toInt() and 0xFF)
        if (an == 0) return null
        var off = 12
        repeat(qd) {
            off = skipName(resp, off) ?: return null
            if (off + 4 > resp.size) return null
            off += 4
        }
        repeat(an) {
            off = skipName(resp, off) ?: return null
            if (off + 10 > resp.size) return null
            val rtype = ((resp[off].toInt() and 0xFF) shl 8) or (resp[off + 1].toInt() and 0xFF)
            val rclass = ((resp[off + 2].toInt() and 0xFF) shl 8) or (resp[off + 3].toInt() and 0xFF)
            val rdlen = ((resp[off + 8].toInt() and 0xFF) shl 8) or (resp[off + 9].toInt() and 0xFF)
            val rdata = off + 10
            if (rdata + rdlen > resp.size) return null
            if (rtype == 1 && rclass == 1 && rdlen == 4) {
                return resp.copyOfRange(rdata, rdata + 4)
            }
            off = rdata + rdlen
        }
        return null
    }

    private fun skipName(pkt: ByteArray, start: Int): Int? {
        var off = start
        var jumps = 0
        while (off < pkt.size) {
            val len = pkt[off].toInt() and 0xFF
            if (len == 0) return off + 1
            if ((len and 0xC0) == 0xC0) return if (off + 2 <= pkt.size) off + 2 else null
            if (len > 63 || off + 1 + len > pkt.size) return null
            off += 1 + len
            jumps++
            if (jumps > 128) return null
        }
        return null
    }

    private fun readFully(input: InputStream, buf: ByteArray) {
        var off = 0
        while (off < buf.size) {
            val n = input.read(buf, off, buf.size - off)
            if (n < 0) throw java.io.EOFException()
            off += n
        }
    }

    private fun relay(input: InputStream, output: OutputStream) {
        val buf = ByteArray(16384)
        try {
            while (true) {
                val n = input.read(buf)
                if (n <= 0) break
                output.write(buf, 0, n)
                output.flush()
            }
        } catch (_: Exception) {
        }
    }
}
