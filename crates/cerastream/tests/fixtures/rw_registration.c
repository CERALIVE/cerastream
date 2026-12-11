#include <fcntl.h>
#include <gst/gst.h>
#include <unistd.h>

#define PACKAGE "cerastream-test"

static gboolean register_features(GstPlugin *plugin) {
    int fd = open("/dev/null", O_RDWR | O_CLOEXEC);
    if (fd < 0)
        return FALSE;
    close(fd);
    return gst_element_register(plugin, "cerastreamrwcontrol", GST_RANK_NONE, GST_TYPE_BIN)
        && gst_element_register(plugin, "mpph264enc", GST_RANK_NONE, GST_TYPE_BIN);
}

GST_PLUGIN_DEFINE(GST_VERSION_MAJOR, GST_VERSION_MINOR, csrwcontrol,
    "Registration needs a read-write open", register_features,
    "1.0", "LGPL", "cerastream-test", "cerastream-test")
