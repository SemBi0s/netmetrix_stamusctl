package troubleshoot

import (
	"github.com/gin-gonic/gin"
	"golang.org/x/sys/unix"
)

// dmesg returns the last messages of the kernel log, up to size bytes.
func dmesg(size int) []byte {
	b := make([]byte, size)
	n, err := unix.Klogctl(unix.SYSLOG_ACTION_READ_ALL, b)
	if err != nil {
		return []byte{}
	}
	return b[:n]
}

// kernelHandler godoc
// @Summary Logs of the kernel
// @Description Will return the logs of the kernel
// @Tags logs
// @Produce json
// @Success 200 {object} pkg.SuccessResponse "Kernel logs"
// @Failure 500 {object} pkg.ErrorResponse "Internal server error with explanation"
// @Router /troubleshoot/kernel [post]
func kernelHandler(c *gin.Context) {
	msg := dmesg(32768)
	c.JSON(200, gin.H{"message": msg})
}
