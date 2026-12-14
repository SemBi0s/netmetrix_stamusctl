package docker

import (
	"context"
	"errors"
	"io"
	"iter"
	"strings"

	"github.com/moby/moby/api/types/container"
	"github.com/moby/moby/api/types/image"
	"github.com/moby/moby/api/types/jsonstream"
	"github.com/moby/moby/api/types/network"
	"github.com/moby/moby/client"
)

// mockPullResponse is an ImagePullResponse of which only the reader is used.
type mockPullResponse struct {
	io.ReadCloser
}

func (mockPullResponse) JSONMessages(context.Context) iter.Seq2[jsonstream.Message, error] {
	return func(func(jsonstream.Message, error) bool) {}
}

func (mockPullResponse) Wait(context.Context) error { return nil }

type mockCli struct {
	failImageList       bool
	failImageRemove     bool
	failNetworkList     bool
	failImagePull       bool
	failContainerCreate bool
	failContainerStart  bool
	failContainerWait   bool
	failContainerLogs   bool
	failContainerRemove bool
}

func (m *mockCli) ImageList(ctx context.Context, options client.ImageListOptions) (client.ImageListResult, error) {
	if m.failImageList {
		return client.ImageListResult{}, errors.New("mock error")
	}

	return client.ImageListResult{Items: []image.Summary{
		{
			RepoTags: []string{"test"},
			ID:       "1",
		},
		{
			RepoTags: []string{},
			ID:       "2",
		},
	}}, nil
}

func (m *mockCli) ImageRemove(ctx context.Context, imageID string, options client.ImageRemoveOptions) (client.ImageRemoveResult, error) {
	if m.failImageRemove {
		return client.ImageRemoveResult{}, errors.New("mock error")
	}
	return client.ImageRemoveResult{Items: []image.DeleteResponse{
		{
			Deleted:  imageID,
			Untagged: imageID,
		},
	}}, nil
}

func (m *mockCli) NetworkList(ctx context.Context, options client.NetworkListOptions) (client.NetworkListResult, error) {
	if m.failNetworkList {
		return client.NetworkListResult{}, errors.New("mock error")
	}
	return client.NetworkListResult{Items: []network.Summary{
		{Network: network.Network{Name: "test1", ID: "1"}},
		{Network: network.Network{Name: "test2", ID: "2"}},
	}}, nil
}

func (m *mockCli) ImagePull(ctx context.Context, refStr string, options client.ImagePullOptions) (client.ImagePullResponse, error) {
	if m.failImagePull {
		return nil, errors.New("mock error")
	}

	stringReader := strings.NewReader("mock")
	return mockPullResponse{io.NopCloser(stringReader)}, nil
}

func (m *mockCli) ContainerCreate(ctx context.Context, options client.ContainerCreateOptions) (client.ContainerCreateResult, error) {
	if m.failContainerCreate {
		return client.ContainerCreateResult{}, errors.New("mock error")
	}

	return client.ContainerCreateResult{
		ID: "1",
	}, nil
}

func (m *mockCli) ContainerStart(ctx context.Context, containerID string, options client.ContainerStartOptions) (client.ContainerStartResult, error) {
	if m.failContainerStart {
		return client.ContainerStartResult{}, errors.New("mock error")
	}

	return client.ContainerStartResult{}, nil
}

func (m *mockCli) ContainerWait(ctx context.Context, containerID string, options client.ContainerWaitOptions) client.ContainerWaitResult {
	response := make(chan container.WaitResponse)
	err := make(chan error)

	if m.failContainerWait {
		go func() {
			for {
				err <- errors.New("mock error wait")
			}
		}()
		return client.ContainerWaitResult{Result: response, Error: err}
	}

	close(response)
	close(err)
	return client.ContainerWaitResult{Result: response, Error: err}
}

func (m *mockCli) ContainerLogs(ctx context.Context, containerID string, options client.ContainerLogsOptions) (client.ContainerLogsResult, error) {
	if m.failContainerLogs {
		return nil, errors.New("mock error")
	}

	stringReader := strings.NewReader("mock")
	return io.NopCloser(stringReader), nil
}

func (m *mockCli) ContainerRemove(ctx context.Context, containerID string, options client.ContainerRemoveOptions) (client.ContainerRemoveResult, error) {
	if m.failContainerRemove {
		return client.ContainerRemoveResult{}, errors.New("mock error")
	}

	return client.ContainerRemoveResult{}, nil
}

func (m *mockCli) Close() error {
	return nil
}
