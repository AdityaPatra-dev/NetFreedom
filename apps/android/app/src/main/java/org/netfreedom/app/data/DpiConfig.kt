package org.netfreedom.app.data

data class DpiConfig(
    val splitPos: String = "1",
    val fakeTtl: Int = 4,
    val fakeSni: String = "cloudflare.com",
    val splitHttpReq: Boolean = true,
    val autoDesync: Boolean = true,
    val ttlModifier: Int = -1,
    val tcpFastOpen: Boolean = false
) {
    fun toCliArgs(
        listenIp: String = "127.0.0.1",
        listenPort: Int = 1080,
        disableFakeTtl: Boolean = false
    ): List<String> {
        val args = mutableListOf(
            "-i", listenIp,
            "-p", listenPort.toString(),
            "-c", "4096",
            "-K", "tls,http",
            "-T", "15",
            "-u", "300"
        )

        if (splitPos.isNotEmpty()) {
            args.add("-s")
            args.add(splitPos)
        }
        if (!disableFakeTtl && ttlModifier != 0) {
            args.add("-f")
            args.add(ttlModifier.toString())
            if (fakeTtl > 0) {
                args.add("-t")
                args.add(fakeTtl.toString())
            }
        }
        if (disableFakeTtl || (fakeSni.isNotEmpty() && ttlModifier == 0)) {
            args.add("-d")
            args.add("1+s")
        }
        if (autoDesync) {
            if (disableFakeTtl) {
                args.addAll(
                    listOf(
                        "-A", "torst,redirect,ssl_err", "-s", "1+s", "-d", "2+s",
                        "-A", "torst,redirect,ssl_err", "-r", "1+s",
                        "-A", "torst,redirect,ssl_err", "-o", "1"
                    )
                )
            } else {
                args.addAll(
                    listOf(
                        "-A", "torst,redirect,ssl_err", "-s", "1+s", "-d", "2+s",
                        "-A", "torst,redirect,ssl_err", "-f", "-1", "-t", "4", "-r", "1+s",
                        "-A", "torst,redirect,ssl_err", "-o", "1"
                    )
                )
            }
        }
        if (tcpFastOpen) {
            args.add("-F")
        }
        return args
    }
}
