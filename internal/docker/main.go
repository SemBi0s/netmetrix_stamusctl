package docker

import (
	"context"
	"runtime/debug"
	"sync"

	"github.com/moby/moby/client"
)

// IClient defines the interface for Docker client operations.
type IClient interface {
	ImageList(ctx context.Context, options client.ImageListOptions) (client.ImageListResult, error)
	ImageRemove(ctx context.Context, imageID string, options client.ImageRemoveOptions) (client.ImageRemoveResult, error)
	NetworkList(ctx context.Context, options client.NetworkListOptions) (client.NetworkListResult, error)
	ImagePull(ctx context.Context, refStr string, options client.ImagePullOptions) (client.ImagePullResponse, error)
	ContainerCreate(ctx context.Context, options client.ContainerCreateOptions) (client.ContainerCreateResult, error)
	ContainerStart(ctx context.Context, containerID string, options client.ContainerStartOptions) (client.ContainerStartResult, error)
	ContainerWait(ctx context.Context, containerID string, options client.ContainerWaitOptions) client.ContainerWaitResult
	ContainerLogs(ctx context.Context, containerID string, options client.ContainerLogsOptions) (client.ContainerLogsResult, error)
	ContainerRemove(ctx context.Context, containerID string, options client.ContainerRemoveOptions) (client.ContainerRemoveResult, error)
	Close() error
}

var (
	ctx        = context.Background()
	cli        IClient
	dockerOnce sync.Once
	rawClient  *client.Client
)

func init() {
	initClient()
}

func initClient() {
	dockerOnce.Do(func() {
		docker, err := client.New(client.FromEnv)
		if err != nil {
			debug.PrintStack()
			panic(err)
		}
		rawClient = docker
		cli = docker
	})
}

// Close closes the global Docker client connection.
// This should be called during application shutdown.
func Close() error {
	if rawClient != nil {
		return rawClient.Close()
	}
	return nil
}

// Client returns the global Docker client.
func Client() IClient {
	return cli
}
