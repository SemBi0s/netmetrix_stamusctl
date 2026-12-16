package handlers

import (
	// Core

	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime/debug"
	"strings"

	// Internal

	"stamus-ctl/internal/app"
	"stamus-ctl/internal/docker"
	"stamus-ctl/internal/logging"
	"stamus-ctl/internal/utils"

	"github.com/moby/moby/api/pkg/stdcopy"
	"github.com/moby/moby/api/types/container"
	"github.com/moby/moby/api/types/mount"
	"github.com/moby/moby/api/types/network"
	"github.com/moby/moby/client"
	"github.com/spf13/afero"
	"gopkg.in/yaml.v3"
)

type ReadPcapParams struct {
	Config   string
	PcapPath string
}

func initCli() *client.Client {
	docker, err := client.New(client.FromEnv)
	cli := docker

	if err != nil {
		debug.PrintStack()
		panic(err)
	}

	return cli
}

func createConfig(configName, pcap string, image string) (container.Config, container.HostConfig, network.NetworkingConfig, error) {
	splitted := strings.Split(pcap, "/")
	pcapName := splitted[len(splitted)-1]

	// Docker bind mounts need absolute sources: resolve both paths against
	// the working directory unless they are already absolute.
	dir, err := filepath.Abs(configName)
	if err != nil {
		return container.Config{}, container.HostConfig{}, network.NetworkingConfig{}, err
	}
	pcapSource, err := filepath.Abs(pcap)
	if err != nil {
		return container.Config{}, container.HostConfig{}, network.NetworkingConfig{}, err
	}

	config := container.Config{
		Image:      image,
		Entrypoint: []string{"/docker-entrypoint.sh"},
		Cmd: []string{"-vvv -k none -r /replay/" + pcapName +
			" --runmode autofp -l /var/log/suricata --set sensor-name=" + pcapName},
	}

	hostConfig := container.HostConfig{
		AutoRemove: true,
		Mounts: []mount.Mount{
			{
				Type:   mount.TypeBind,
				Source: filepath.Join(dir, "containers-data/suricata/etc"),
				Target: "/etc/suricata",
			},
			{
				Type:   mount.TypeBind,
				Source: filepath.Join(dir, "containers-data/suricata/rules"),
				Target: "/etc/suricata/rules",
			},
			{
				Type:   mount.TypeBind,
				Source: filepath.Join(dir, "containers-data/suricata/logs"),
				Target: "/var/log/suricata",
			},
			{
				Type:   mount.TypeBind,
				Source: filepath.Join(dir, "fpc"),
				Target: "/var/log/suricata/fpc",
			},
			{
				Type:     mount.TypeBind,
				Source:   pcapSource,
				Target:   "/replay/" + pcapName,
				ReadOnly: true,
			},
		},
		CapAdd: []string{"net_admin", "sys_nice"},
	}

	var networkConfig network.NetworkingConfig
	return config, hostConfig, networkConfig, nil
}

// runReplay runs the replay; tests replace it to avoid Docker.
var runReplay = runContainer

func runContainer(configName, pcap string) error {
	logger := logging.Sugar.With("name", "suricata-readpcap")
	cli := initCli()
	ctx := context.Background()

	// Resolve suricata image from compose or fallback to default
	image, err := resolveSuricataImage(configName)
	if err != nil {
		logger.With("error", err).Warn("image resolution failed; using default")
	}

	config, hostConfig, networkConfig, err := createConfig(configName, pcap, image)
	if err != nil {
		return fmt.Errorf("container configs: %w", err)
	}

	reg, name := splitImageRef(image)
	if _, err := docker.PullImageIfNotExisted(reg, name); err != nil {
		return fmt.Errorf("image pull: %w", err)
	}

	resp, err := cli.ContainerCreate(ctx, client.ContainerCreateOptions{
		Config:           &config,
		HostConfig:       &hostConfig,
		NetworkingConfig: &networkConfig,
	})
	if err != nil {
		return fmt.Errorf("container create: %w", err)
	}

	// Attach and register the wait before starting, so neither the output
	// nor the exit status is lost if Suricata exits (and is auto-removed)
	// quickly.
	attach, err := cli.ContainerAttach(ctx, resp.ID, client.ContainerAttachOptions{Stream: true, Stdout: true, Stderr: true})
	if err != nil {
		return fmt.Errorf("container attach: %w", err)
	}
	defer attach.Close()
	wait := cli.ContainerWait(ctx, resp.ID, client.ContainerWaitOptions{Condition: container.WaitConditionRemoved})

	if _, err := cli.ContainerStart(ctx, resp.ID, client.ContainerStartOptions{}); err != nil {
		// AutoRemove only applies to a container that ran: remove it here.
		_, _ = cli.ContainerRemove(ctx, resp.ID, client.ContainerRemoveOptions{Force: true})
		return fmt.Errorf("container start: %w", err)
	}

	if _, err := stdcopy.StdCopy(os.Stdout, os.Stderr, attach.Reader); err != nil {
		return fmt.Errorf("reading suricata output: %w", err)
	}

	return replayResult(wait.Result, wait.Error)
}

// replayResult turns the container's wait result into an error when the
// replay did not exit cleanly.
func replayResult(statusCh <-chan container.WaitResponse, errCh <-chan error) error {
	select {
	case err := <-errCh:
		return fmt.Errorf("waiting for suricata: %w", err)
	case status := <-statusCh:
		if status.Error != nil && status.Error.Message != "" {
			return fmt.Errorf("suricata: %s", status.Error.Message)
		}
		if status.StatusCode != 0 {
			return fmt.Errorf("suricata exited with code %d", status.StatusCode)
		}
		return nil
	}
}

// resolveSuricataImage attempts to read the Suricata image from the instance compose file.
// Falls back to default if not found or on error.
func resolveSuricataImage(configPath string) (string, error) {
	// Optional override via env for emergencies
	logger := logging.Sugar.With("name", "resolve-suricata-image")
	if env := os.Getenv("STAMUSCTL_SURICATA_IMAGE"); strings.TrimSpace(env) != "" {
		return env, nil
	}

	// 1) Try effective compose config (handles multi-file setups)
	if img := resolveImageViaComposeConfig(configPath); img != "" {
		logger.With("image", img).Debug("resolved via docker compose config")
		return img, nil
	}

	// 2) Fallback: parse a single compose file for services.suricata.image
	compose := utils.GetComposeFilePath(configPath)
	logger.With("compose", compose).Debug("found compose file")

	b, err := afero.ReadFile(app.FS, compose)
	if err != nil {
		return defaultSuricataImage, err
	}

	type svc struct {
		Image string `yaml:"image"`
	}
	var payload struct {
		Services map[string]svc `yaml:"services"`
	}
	if err := yaml.Unmarshal(b, &payload); err != nil {
		return defaultSuricataImage, err
	}
	if payload.Services == nil {
		return defaultSuricataImage, errors.New("compose missing services")
	}
	s, ok := payload.Services["suricata"]
	if !ok || strings.TrimSpace(s.Image) == "" {
		return defaultSuricataImage, errors.New("suricata image not found in compose")
	}
	logger.With("image", s.Image).Debug("resolved suricata image")
	return s.Image, nil
}

// resolveImageViaComposeConfig runs `docker compose -f <file> config` to get the fully
// resolved compose configuration, then extracts services.suricata.image.
func resolveImageViaComposeConfig(configPath string) string {
	composeFile := utils.GetComposeFilePath(configPath)
	// Run from the compose file directory and reference the file by basename
	fileDir := filepath.Dir(composeFile)
	fileName := filepath.Base(composeFile)
	logging.Sugar.With("dir", fileDir, "file", fileName).Debug("resolving via compose config")
	cmd := exec.Command("docker", "compose", "-f", fileName, "config")
	cmd.Dir = fileDir
	out, err := cmd.CombinedOutput()
	if err != nil {
		logging.Sugar.With("error", err).With("out", string(out)).Info("docker compose config")
		return ""
	}
	type svc struct {
		Image string `yaml:"image"`
	}
	var payload struct {
		Services map[string]svc `yaml:"services"`
	}
	if err := yaml.Unmarshal(out, &payload); err != nil {
		return ""
	}
	if s, ok := payload.Services["suricata"]; ok {
		if strings.TrimSpace(s.Image) != "" {
			return s.Image
		}
	}
	return ""
}

var defaultSuricataImage = "jasonish/suricata:master-amd64"

// splitImageRef splits an image reference into a registry-like prefix and the remainder name:tag.
// Example: "ghcr.io/org/repo:tag" -> ("ghcr.io/org/", "repo:tag"); "jasonish/suricata:tag" -> ("jasonish/", "suricata:tag")
// If there is no slash, returns ("", image).
func splitImageRef(image string) (string, string) {
	idx := strings.LastIndex(image, "/")
	if idx == -1 {
		return "", image
	}
	return image[:idx+1], image[idx+1:]
}

func PcapHandler(params ReadPcapParams) error {
	if _, err := app.FS.Stat(params.Config); os.IsNotExist(err) {
		return errors.New("instance '" + params.Config + "' don't exist")
	}
	if _, err := app.FS.Stat(params.Config + "/containers-data/suricata/etc"); os.IsNotExist(err) {
		return errors.New("instance '" + params.Config + "' seems do not have been started.")
	}

	return runReplay(params.Config, params.PcapPath)
}
