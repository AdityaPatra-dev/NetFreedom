#include "ios_bridge.h"
#include "params.h"

#include <getopt.h>
#include <pthread.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

extern int ciadpi_main(int argc, char **argv);
extern int server_fd;
extern struct params params;

static pthread_mutex_t g_byedpi_lock = PTHREAD_MUTEX_INITIALIZER;
static volatile int g_byedpi_running = 0;
static struct params g_default_params;
static int g_params_saved = 0;

int netfreedom_byedpi_start(int argc, char **argv)
{
    pthread_mutex_lock(&g_byedpi_lock);
    if (g_byedpi_running) {
        pthread_mutex_unlock(&g_byedpi_lock);
        return -1;
    }
    if (!g_params_saved) {
        g_default_params = params;
        g_params_saved = 1;
    } else {
        params = g_default_params;
    }
    g_byedpi_running = 1;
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
