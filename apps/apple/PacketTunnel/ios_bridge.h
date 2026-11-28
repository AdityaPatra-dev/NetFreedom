#ifndef NETFREEDOM_BYEDPI_IOS_BRIDGE_H
#define NETFREEDOM_BYEDPI_IOS_BRIDGE_H

#ifdef __cplusplus
extern "C" {
#endif

/**
 * Starts the ByeDPI (ciadpi) SOCKS5 desynchronization engine synchronously on the calling thread.
 * Must NOT be invoked with the "-D" (daemonize/fork) flag on iOS.
 * Returns 0 on clean shutdown, or non-zero on startup failure.
 */
int netfreedom_byedpi_start(int argc, char **argv);

/**
 * Signals the active ByeDPI event loop to shut down cleanly by closing its listening socket.
 */
void netfreedom_byedpi_stop(void);

#ifdef __cplusplus
}
#endif

#endif /* NETFREEDOM_BYEDPI_IOS_BRIDGE_H */
