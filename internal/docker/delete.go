package docker

import (
	"stamus-ctl/internal/logging"

	"github.com/moby/moby/client"
)

func DeleteDockerImageByName(registry, name string) (bool, error) {
	id, err := GetImageIdFromName(registry, name)
	if err != nil {
		logging.Sugar.Warnw("image id not found", "error", err)
		return false, err
	}

	err = WithRetrySimple(func() error {
		_, removeErr := cli.ImageRemove(ctx, id, client.ImageRemoveOptions{})
		return removeErr
	}, "image-remove")
	if err != nil {
		return false, err
	}

	return true, nil
}
