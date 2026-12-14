package docker

import (
	"bytes"
	"strings"

	"stamus-ctl/internal/logging"

	"github.com/moby/moby/api/types/container"
	"github.com/moby/moby/api/types/mount"
	"github.com/moby/moby/api/types/network"
	"github.com/moby/moby/client"
)

func createConfig(name string, cmd []string, volumes []string, net string) (container.Config, container.HostConfig, network.NetworkingConfig) {
	config := container.Config{
		Image: name,
		Cmd:   cmd,
	}

	hostConfig := container.HostConfig{}
	var mounts []mount.Mount
	for _, volume := range volumes {
		split := strings.Split(volume, ":")
		mount := mount.Mount{
			Type:   mount.TypeBind,
			Source: split[0],
			Target: split[1],
		}
		mounts = append(mounts, mount)
	}
	hostConfig.Mounts = mounts
	if net == "host" {
		hostConfig.NetworkMode = "host"
	}

	var networkConfig network.NetworkingConfig
	return config, hostConfig, networkConfig
}

func RunContainer(name string, cmd []string, volumes []string, net string) (string, error) {
	logger := logging.Sugar.With("name", name, "cmd", cmd, "volumes", volumes, "net", net)
	config, hostConfig, networkConfig := createConfig(name, cmd, volumes, net)

	var resp client.ContainerCreateResult
	err := WithRetrySimple(func() error {
		var createErr error
		resp, createErr = cli.ContainerCreate(ctx, client.ContainerCreateOptions{
			Config:           &config,
			HostConfig:       &hostConfig,
			NetworkingConfig: &networkConfig,
		})
		return createErr
	}, "container-create")
	if err != nil {
		logger.With("error", err).Error("container create")
		return "", err
	}

	err = WithRetrySimple(func() error {
		_, startErr := cli.ContainerStart(ctx, resp.ID, client.ContainerStartOptions{})
		return startErr
	}, "container-start")
	if err != nil {
		logger.With("error", err).Error("container start")
		return "", err
	}

	wait := cli.ContainerWait(ctx, resp.ID, client.ContainerWaitOptions{
		Condition: container.WaitConditionNotRunning,
	})
	select {
	case err := <-wait.Error:
		if err != nil {
			logger.With("error", err).Error("container wait")
			return "", err
		}
	case <-wait.Result:
	}

	var out bytes.Buffer
	err = WithRetrySimple(func() error {
		reader, logsErr := cli.ContainerLogs(ctx, resp.ID, client.ContainerLogsOptions{
			ShowStdout: true,
		})
		if logsErr != nil {
			return logsErr
		}
		defer reader.Close()

		out.Reset()
		_, readErr := out.ReadFrom(reader)
		return readErr
	}, "container-logs")
	if err != nil {
		logger.With("error", err).Error("container logs")
		return "", err
	}

	output := out.String()

	logger.Debugw("run output", "output", output)

	err = WithRetrySimple(func() error {
		_, removeErr := cli.ContainerRemove(ctx, resp.ID, client.ContainerRemoveOptions{RemoveVolumes: true, Force: true})
		return removeErr
	}, "container-remove")
	if err != nil {
		logger.With("error", err).Error("container remove")
		return "", err
	}

	return output, nil
}
