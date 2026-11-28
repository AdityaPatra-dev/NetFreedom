#include "ios_bridge.h"

#include <getopt.h>
#include <pthread.h>
#include <sys/socket.h>
#include <unistd.h>

extern int ciadpi_main(int argc, char **argv);
extern int server_fd;

static pthread_mutex_t g_byedpi_lock = PTHREAD_MUTEX_INITIALIZER;
static volatile int g_byedpi_running = 0;

int netfreedom_byedpi_start(int argc, char **argv)
{
    pthread_mutex_lock(&g_byedpi_lock);
    if (g_byedpi_running) {
        pthread_mutex_unlock(&g_byedpi_lock);
        return -1;
    }
    g_byedpi_running = 1;
    /* Reset POSIX/BSD getopt state so repeated start/stop cycles parse cleanly */
    optind = 1;
#if defined(__APPLE__) || defined(__FreeBSD__)
    optreset = 1;
#endif
    pthread_mutex_unlock(&g_byedpi_lock);

    int rc = ciadpi_main(argc, argv);

    pthread_mutex_lock(&g_byedpi_lock);
    g_byedpi_running = 0;
    pthread_mutex_unlock(&g_byedpi_lock);
    return rc;
}

void netfreedom_byedpi_stop(void)
{
    pthread_mutex_lock(&g_byedpi_lock);
    if (server_fd > 0) {
        shutdown(server_fd, SHUT_RDWR);
        close(server_fd);
        server_fd = -1;
    }
    pthread_mutex_unlock(&g_byedpi_lock);
}
