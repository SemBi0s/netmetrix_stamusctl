package models

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"

	"github.com/moby/moby/client"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// The daemon sends the rendered progress up to API 1.51, and only its detail
// from 1.52: the user must see the same line with both.
func TestTryPullConfig_ShowsProgress(t *testing.T) {
	for name, line := range map[string]string{
		"old API": `{"status":"Downloading","progress":"[=> ] 50B/100B","progressDetail":{"current":50,"total":100}}`,
		"new API": `{"status":"Downloading","progressDetail":{"current":50,"total":100}}`,
	} {
		t.Run(name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				io.WriteString(w, line+"\n"+`{"status":"Pull complete","progressDetail":{}}`+"\n")
			}))
			defer server.Close()
			cli, err := client.New(client.WithHost("tcp://"+strings.TrimPrefix(server.URL, "http://")), client.WithAPIVersion("1.52"))
			require.NoError(t, err)
			defer cli.Close()

			stdout := os.Stdout
			reader, writer, err := os.Pipe()
			require.NoError(t, err)
			os.Stdout = writer
			err = (&RegistryInfo{}).TryPullConfig(context.Background(), cli, "", "example.com/image:tag")
			os.Stdout = stdout
			writer.Close()
			require.NoError(t, err)

			out, err := io.ReadAll(reader)
			require.NoError(t, err)
			assert.Contains(t, string(out), "\rDownloading [")
			assert.Contains(t, string(out), "50B/100B")
			assert.NotContains(t, string(out), "Pull complete")
		})
	}
}
